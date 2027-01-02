//! `sous-push import`, which sends the devices of a file to a server. It keeps no state: the import
//! changes nothing that is there already, so a file can be sent again from any line.

mod rows;

use std::{
    ffi::OsString,
    fs::File,
    io::{self, BufRead, BufReader, Write},
    time::Duration,
};

use anyhow::{Context, bail, ensure};
use kitchen_config::{ConfigError, EnvReader, Secret};
use reqwest::{Client, Response, StatusCode, Url};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use tokio::time::sleep;

use crate::{
    config::PREFIX,
    model::now,
    providers::{Backoff, retry_after},
};
use rows::{MAX_ROW_BYTES, Rows};

const USAGE: &str = "usage: sous-push import <file> --url <url of the server> --app <app> \
                     [--read-topics] [--from-line <number>], with the API key in SOUS_PUSH_API_KEY; \
                     the file - is the standard input";

/// The API takes no more.
const MAX_ROWS: usize = 1000;

/// The server asks Google for the topics of each device, and a request must not take too long.
const MAX_ROWS_WITH_TOPICS: usize = 200;

/// A part ends when it has so much. With one more row, it is still less than the API takes.
const MAX_PART_BYTES: usize = 2 * MAX_ROW_BYTES;

/// The server ends each request before that.
const TIMEOUT: Duration = Duration::from_mins(1);

/// With the waits between them, a server can be away for some minutes, or Google can refuse requests
/// until the next minute of its quota.
const MAX_TRIES: u32 = 8;
const MAX_WAIT: Duration = Duration::from_mins(1);

#[derive(Debug, PartialEq)]
struct Options {
    /// `None` for the standard input.
    file: Option<OsString>,
    url: Url,
    app: String,
    read_topics: bool,
    from_line: u64,
}

impl Options {
    /// No argument is quoted in an error, because one at a wrong place can be a secret.
    fn read(mut arguments: impl Iterator<Item = OsString>) -> anyhow::Result<Self> {
        let (mut file, mut url, mut app) = (None, None, None);
        let (mut read_topics, mut from_line) = (false, 1);
        while let Some(argument) = arguments.next() {
            let mut value = |name: &str| {
                let value = arguments.next().and_then(|value| value.into_string().ok());
                value.with_context(|| format!("{name} needs a value; {USAGE}"))
            };
            match argument.to_str() {
                Some("--url") => url = Some(value("--url")?),
                Some("--app") => app = Some(value("--app")?),
                Some("--read-topics") => read_topics = true,
                Some("--from-line") => {
                    let number = value("--from-line")?.parse().ok();
                    from_line = number.context("--from-line must be the number of a line")?;
                }
                Some(option) if option.starts_with("--") => bail!("unknown option; {USAGE}"),
                _ if file.is_none() => file = Some(argument),
                _ => bail!("there is more than one file; {USAGE}"),
            }
        }
        let (Some(file), Some(url), Some(app)) = (file, url, app) else {
            bail!("{USAGE}");
        };
        let url = Url::parse(&url).ok();
        let url = url.filter(|url| matches!(url.scheme(), "http" | "https"));
        Ok(Self {
            file: (file != "-").then_some(file),
            url: url.context("--url must be a complete URL with http or https")?,
            app,
            read_topics,
            from_line,
        })
    }

    fn endpoint(&self) -> Url {
        let mut url = self.url.clone();
        url.path_segments_mut()
            .expect("http and https have a path")
            .pop_if_empty()
            .extend(["v1", "apps", &self.app, "devices", "import"]);
        url
    }
}

pub async fn run(arguments: impl Iterator<Item = OsString>) -> anyhow::Result<()> {
    let options = Options::read(arguments)?;
    let api_key = api_key()?;
    let http = kitchen_http::client().timeout(TIMEOUT).build()?;
    let input: Box<dyn BufRead> = match &options.file {
        Some(file) => {
            let file = File::open(file).context("cannot open the file")?;
            Box::new(BufReader::new(file))
        }
        None => Box::new(io::stdin().lock()),
    };
    let server = Server {
        http,
        endpoint: options.endpoint(),
        api_key,
        first_wait: Duration::from_secs(1),
    };
    import(
        &options,
        &server,
        input,
        &mut io::stdout(),
        &mut io::stderr(),
    )
    .await
}

fn api_key() -> anyhow::Result<Secret> {
    let mut env = EnvReader::new(PREFIX, std::env::vars_os());
    let api_key = env.required("API_KEY");
    match env.finish() {
        (problems, _) if problems.is_empty() => Ok(Secret::new(api_key)),
        (problems, _) => Err(ConfigError(problems).into()),
    }
}

#[derive(Serialize)]
struct Part<'a> {
    rows: &'a [Box<RawValue>],
    read_topics: bool,
}

#[derive(Default, Deserialize)]
struct Answer {
    imported: u64,
    known: u64,
    invalid: Vec<Invalid>,
}

#[derive(Deserialize)]
struct Invalid {
    row: usize,
    code: String,
    message: String,
}

#[derive(Default)]
struct Totals {
    imported: u64,
    known: u64,
    invalid: usize,
}

/// Sends the rows in parts, one after the other. After each part it writes the line to go on from, and
/// to `errors` the rows that were invalid.
async fn import(
    options: &Options,
    server: &Server,
    input: impl BufRead,
    output: &mut impl Write,
    errors: &mut impl Write,
) -> anyhow::Result<()> {
    let max_rows = match options.read_topics {
        true => MAX_ROWS_WITH_TOPICS,
        false => MAX_ROWS,
    };
    let mut rows = Rows::new(input)?;
    let mut totals = Totals::default();
    let mut next_line = options.from_line;
    loop {
        let (mut lines, mut part) = (Vec::new(), Vec::new());
        let mut invalid = Vec::new();
        let mut size = 0;
        let mut is_last = true;
        // Rows before one that cannot be read are still sent.
        let mut problem = None;
        let mut after = next_line;
        loop {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(error) => {
                    problem = Some(error);
                    break;
                }
            };
            if row.line < options.from_line {
                continue;
            }
            after = rows.lines() + 1;
            match row.json {
                Ok(json) => {
                    size += json.get().len();
                    lines.push(row.line);
                    part.push(json);
                }
                Err(message) => invalid.push((row.line, "malformed_row".to_owned(), message)),
            }
            if part.len() == max_rows || size >= MAX_PART_BYTES || invalid.len() == MAX_ROWS {
                is_last = false;
                break;
            }
        }

        if !part.is_empty() {
            let answer = server.send(&part, options.read_topics, errors).await;
            let answer = answer.with_context(|| go_on(next_line))?;
            totals.imported += answer.imported;
            totals.known += answer.known;
            for Invalid { row, code, message } in answer.invalid {
                let line = lines.get(row).with_context(|| {
                    format!(
                        "the server named a row that was not sent; {}",
                        go_on(next_line)
                    )
                })?;
                invalid.push((*line, code, message));
            }
        }
        invalid.sort_by_key(|(line, ..)| *line);
        totals.invalid += invalid.len();
        for (line, code, message) in invalid {
            writeln!(errors, "line {line}: {code}: {message}")?;
        }
        next_line = after;
        if let Some(problem) = problem {
            return Err(problem.context(go_on(next_line)));
        }
        let Totals {
            imported,
            known,
            invalid,
        } = totals;
        let counts = format!("{imported} imported, {known} known, {invalid} invalid");
        if is_last {
            writeln!(output, "done: {counts}")?;
            return Ok(());
        }
        writeln!(output, "{counts}; the next line is {next_line}")?;
    }
}

fn go_on(line: u64) -> String {
    format!("the import stopped; go on with --from-line {line}")
}

struct Server {
    http: Client,
    endpoint: Url,
    api_key: Secret,
    first_wait: Duration,
}

impl Server {
    /// Sends a part until the server takes it. A repeat is safe, also when only the answer was lost.
    async fn send(
        &self,
        rows: &[Box<RawValue>],
        read_topics: bool,
        errors: &mut impl Write,
    ) -> anyhow::Result<Answer> {
        let part = Part { rows, read_topics };
        let body = serde_json::to_vec(&part).expect("rows are JSON");
        let mut tries = 0;
        loop {
            tries += 1;
            let request = self
                .http
                .post(self.endpoint.clone())
                .bearer_auth(self.api_key.expose())
                .header("content-type", "application/json")
                .body(body.clone());
            let (problem, wait) = match request.send().await {
                Ok(response) if response.status() == StatusCode::OK => {
                    let answer = response.json().await;
                    match answer {
                        Ok(answer) => return Ok(answer),
                        Err(error) => (kitchen_http::describe(error), None),
                    }
                }
                Ok(response) => {
                    let status = response.status();
                    let is_temporary =
                        status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS;
                    let wait = retry_after(response.headers(), now());
                    let problem = problem_of(response).await;
                    ensure!(is_temporary, "{problem}");
                    (problem, wait)
                }
                Err(error) => (kitchen_http::describe(error), None),
            };
            ensure!(tries < MAX_TRIES, "{problem}");
            let backoff = Backoff {
                at_least: wait,
                ..Backoff::doubling(self.first_wait)
            };
            let wait = backoff.after(tries).min(MAX_WAIT);
            let seconds = wait.as_secs_f64().ceil();
            writeln!(errors, "{problem}; trying again in {seconds} s")?;
            sleep(wait).await;
        }
    }
}

/// What the server says about a request that it did not take.
async fn problem_of(response: Response) -> String {
    #[derive(Deserialize)]
    struct Refused {
        error: Problem,
    }

    #[derive(Deserialize)]
    struct Problem {
        code: String,
        message: String,
    }

    let status = response.status().as_u16();
    match response.json::<Refused>().await {
        Ok(Refused { error }) => {
            let Problem { code, message } = error;
            format!("the server answered {status} {code}: {message}")
        }
        // Something between here and the server may have answered.
        Err(_) => format!("the server answered {status}"),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use axum::{Json, Router, http::HeaderMap, response::IntoResponse, routing::post};
    use kitchen_telemetry::testing::serve;
    use serde_json::{Value, json};

    use super::*;

    const PATH: &str = "/push/v1/apps/shop/devices/import";

    fn options(arguments: &str) -> anyhow::Result<Options> {
        Options::read(arguments.split(' ').map(OsString::from))
    }

    /// Answers with these statuses, and then imports everything but rows without a user. The bodies are
    /// those of the requests that worked.
    async fn fake_server(statuses: &'static [u16]) -> (Server, Arc<Mutex<Vec<Value>>>) {
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::clone(&bodies);
        let left = Arc::new(Mutex::new(statuses.iter()));
        let answer = async move |headers: HeaderMap, Json(body): Json<Value>| {
            assert_eq!(headers["authorization"], "Bearer secret");
            if let Some(status) = left.lock().unwrap().next() {
                let status = StatusCode::from_u16(*status).unwrap();
                let error = json!({ "error": { "code": "code", "message": "because" } });
                return (status, Json(error)).into_response();
            }
            let rows = body["rows"].as_array().unwrap().clone();
            shared.lock().unwrap().push(body);
            let is_wrong = |(_, row): &(usize, &Value)| row["user"].is_null();
            let wrong = rows.iter().enumerate().filter(is_wrong).map(|(index, _)| {
                json!({ "row": index, "code": "invalid_request", "message": "no user" })
            });
            let wrong: Vec<_> = wrong.collect();
            let imported = rows.len() - wrong.len();
            Json(json!({ "imported": imported, "known": 0, "invalid": wrong })).into_response()
        };
        let url = serve(Router::new().route(PATH, post(answer))).await;
        let options = options(&format!("- --app shop --url {url}/push/")).unwrap();
        let server = Server {
            http: Client::new(),
            endpoint: options.endpoint(),
            api_key: Secret::new("secret"),
            first_wait: Duration::from_millis(1),
        };
        (server, bodies)
    }

    struct Ran {
        result: anyhow::Result<()>,
        output: String,
        errors: String,
    }

    async fn run(server: &Server, arguments: &str, file: &str) -> Ran {
        let options = options(&format!("- --app shop --url http://a {arguments}"));
        let options = options.unwrap();
        let (mut output, mut errors) = (Vec::new(), Vec::new());
        let result = import(&options, server, file.as_bytes(), &mut output, &mut errors);
        Ran {
            result: result.await,
            output: String::from_utf8(output).unwrap(),
            errors: String::from_utf8(errors).unwrap(),
        }
    }

    fn file(rows: usize) -> String {
        (0..rows)
            .map(|number| format!("{{\"user\":\"ann\",\"token\":\"{number}\"}}\n"))
            .collect()
    }

    #[test]
    fn reads_the_arguments_without_quoting_them() {
        let read = options("a.csv --url https://a.example --app shop --from-line 7").unwrap();
        let expected = Options {
            file: Some("a.csv".into()),
            url: "https://a.example".parse().unwrap(),
            app: "shop".into(),
            read_topics: false,
            from_line: 7,
        };
        assert_eq!(read, expected);
        let endpoint = read.endpoint();
        assert_eq!(endpoint.path(), "/v1/apps/shop/devices/import");
        let input = options("- --read-topics --url http://a --app shop").unwrap();
        assert!(input.file.is_none() && input.read_topics);

        for (arguments, problem) in [
            ("a.csv --app shop", "usage: "),
            ("a.csv --app shop --url hunter2", "--url must be"),
            ("a.csv --app shop --url file:///hunter2", "--url must be"),
            ("a.csv --app", "--app needs a value"),
            ("a.csv --hunter2 a", "unknown option"),
            ("a.csv hunter2", "there is more than one file"),
            ("a.csv --from-line hunter2", "--from-line must be"),
        ] {
            let error = options(arguments).unwrap_err().to_string();
            assert!(error.starts_with(problem), "{arguments}: {error}");
            assert!(!error.contains("hunter2"), "{arguments}: {error}");
        }
    }

    #[tokio::test]
    async fn sends_parts_and_names_the_lines_of_invalid_rows() {
        let (server, bodies) = fake_server(&[]).await;
        let mut lines: Vec<_> = file(1003).lines().map(str::to_owned).collect();
        lines[2] = "hunter2".into();
        lines[4] = "{\"token\":\"hunter2\"}".into();
        lines[1002] = "{\"token\":\"hunter2\"}".into();

        let ran = run(&server, "", &lines.join("\n")).await;

        ran.result.unwrap();
        assert_eq!(
            ran.errors,
            "line 3: malformed_row: the line is not JSON\n\
             line 5: invalid_request: no user\n\
             line 1003: invalid_request: no user\n"
        );
        assert_eq!(
            ran.output,
            "999 imported, 0 known, 2 invalid; the next line is 1002\n\
             done: 1000 imported, 0 known, 3 invalid\n"
        );
        let bodies = bodies.lock().unwrap();
        let sizes = bodies.iter().map(|body| {
            assert_eq!(body["read_topics"], false);
            body["rows"].as_array().unwrap().len()
        });
        assert_eq!(sizes.collect::<Vec<_>>(), [1000, 2]);
    }

    #[tokio::test]
    async fn goes_on_from_the_line_that_it_named() {
        // The first part arrives, and the second one is refused.
        let (server, bodies) = fake_server(&[]).await;
        let file = file(450);
        let first = run(&server, "--read-topics", &file[..file.len() / 2]).await;
        assert!(first.output.contains("the next line is 201\n"));
        bodies.lock().unwrap().clear();

        let (refusing, _) = fake_server(&[403]).await;
        let stopped = run(&refusing, "--read-topics --from-line 201", &file).await;
        let error = format!("{:#}", stopped.result.unwrap_err());
        assert_eq!(
            error,
            "the import stopped; go on with --from-line 201: the server answered 403 code: because"
        );

        let rest = run(&server, "--read-topics --from-line 201", &file).await;
        rest.result.unwrap();
        assert!(
            rest.output
                .ends_with("done: 250 imported, 0 known, 0 invalid\n")
        );
        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies[0]["read_topics"], true);
        assert_eq!(bodies[0]["rows"][0]["token"], "200");
    }

    #[tokio::test]
    async fn sends_what_comes_before_a_row_without_an_end() {
        let (server, bodies) = fake_server(&[]).await;
        let file = "user,token,platform\nann,a,ios\n\"ann,b,ios\n";
        let error = run(&server, "", file).await.result.unwrap_err();
        assert!(format!("{error:#}").contains("go on with --from-line 3: a quote in the row"));
        assert_eq!(
            bodies.lock().unwrap()[0]["rows"].as_array().unwrap().len(),
            1
        );
    }

    #[tokio::test]
    async fn tries_a_part_again_while_the_server_is_busy() {
        let (server, bodies) = fake_server(&[503, 429]).await;
        let ran = run(&server, "", &file(1)).await;
        ran.result.unwrap();
        let problems = "the server answered 503 code: because; trying again in 1 s\n\
                        the server answered 429 code: because; trying again in 1 s\n";
        assert_eq!(ran.errors, problems);
        assert_eq!(bodies.lock().unwrap().len(), 1);

        let (server, _) = fake_server(&[500; MAX_TRIES as usize]).await;
        let ran = run(&server, "", &file(1)).await;
        let error = format!("{:#}", ran.result.unwrap_err());
        assert!(error.contains("go on with --from-line 1: the server answered 500"));
    }
}
