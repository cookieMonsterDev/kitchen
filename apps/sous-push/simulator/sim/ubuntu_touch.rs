//! Simulated Ubuntu Touch (UBports) `lomiri-push-service` (`POST /notify`).

use http::{
    Method,
    header::{CONTENT_LENGTH, CONTENT_TYPE},
};
use jiff::Timestamp;
use serde_json::{Map, Value, json};

use super::{
    Checked, Shared, behaviour::Answer, connection::Arrived, credentials::UBUNTU_TOUCH_APP_ID,
};

const MAX_REQUEST_BYTES: usize = 6144;
const MAX_DATA_BYTES_SERVER: usize = 4096;
const MAX_DATA_BYTES_DOCS: usize = 2048;

const ROOT_FIELDS: [&str; 6] = [
    "appid",
    "expire_on",
    "token",
    "data",
    "replace_tag",
    "clear_pending",
];

/// Checks a push request to Ubuntu Touch (`POST /notify`).
pub(super) fn check(_shared: &Shared, request: &Arrived) -> Checked {
    let mut checked = Checked::default();
    if let Err(answer) = check_request(request, &mut checked) {
        checked.refused = Some(answer);
    }
    checked
}

pub(super) fn accepted() -> Answer {
    Answer::new(200).json(&json!({ "ok": true }))
}

pub(super) fn gone() -> Answer {
    error_answer(400, "unknown-token", "Unknown token")
}

pub(super) fn error_answer(status: u16, error: &str, message: &str) -> Answer {
    Answer::new(status).json(&json!({
        "error": error,
        "message": message,
    }))
}

fn check_request(request: &Arrived, checked: &mut Checked) -> Result<(), Answer> {
    let refuse = |checked: &mut Checked, note: &str, answer: Answer| {
        checked.notes.push(note.to_owned());
        answer
    };
    if request.path != "/notify" {
        return Err(refuse(
            checked,
            "unknown Ubuntu Touch path",
            error_answer(404, "invalid-request", "Not found"),
        ));
    }
    if request.method != Method::POST {
        return Err(refuse(
            checked,
            "Ubuntu Touch request must use POST",
            error_answer(405, "invalid-request", "Method not allowed"),
        ));
    }
    if !request.headers.contains_key(CONTENT_LENGTH) {
        return Err(refuse(
            checked,
            "Ubuntu Touch request missing Content-Length",
            error_answer(411, "invalid-request", "Content-Length required"),
        ));
    }
    let is_json = request
        .headers
        .get(CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"application/json"));
    if !is_json {
        return Err(refuse(
            checked,
            "Ubuntu Touch request missing application/json Content-Type",
            error_answer(415, "invalid-request", "Content-Type must be JSON"),
        ));
    }
    if request.body.len() > MAX_REQUEST_BYTES {
        return Err(refuse(
            checked,
            "Ubuntu Touch request body exceeds 6144 bytes",
            error_answer(413, "invalid-request", "Request body too large"),
        ));
    }
    let content: Value = serde_json::from_slice(&request.body).map_err(|_| {
        refuse(
            checked,
            "invalid Ubuntu Touch JSON body",
            error_answer(400, "invalid-request", "Malformed JSON"),
        )
    })?;
    checked.content = content;
    let mut notes = Vec::new();
    let result = check_content(&checked.content, &mut checked.device, &mut notes);
    checked.notes.append(&mut notes);
    result.inspect_err(|answer| {
        checked
            .notes
            .push(format!("ubuntu_touch answered {}", answer.body));
    })
}

fn check_content(
    content: &Value,
    device: &mut String,
    notes: &mut Vec<String>,
) -> Result<(), Answer> {
    let Some(root) = content.as_object() else {
        return Err(error_answer(
            400,
            "invalid-request",
            "Body must be JSON object",
        ));
    };
    check_fields(root, &ROOT_FIELDS)?;

    let Some(appid) = root
        .get("appid")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
    else {
        return Err(error_answer(400, "invalid-request", "appid is required"));
    };
    if appid != UBUNTU_TOUCH_APP_ID {
        return Err(error_answer(
            401,
            "unauthorized",
            "Token does not belong to this appid",
        ));
    }

    let Some(token) = root
        .get("token")
        .and_then(Value::as_str)
        .filter(|tok| !tok.is_empty())
    else {
        return Err(error_answer(400, "unknown-token", "Unknown token"));
    };
    device.clone_from(&token.to_owned());

    let Some(expire_raw) = root.get("expire_on").and_then(Value::as_str) else {
        return Err(error_answer(
            400,
            "invalid-request",
            "expire_on is required",
        ));
    };
    let Ok(expire_at) = expire_raw.parse::<Timestamp>() else {
        return Err(error_answer(400, "invalid-request", "Invalid expiration"));
    };
    if expire_at <= Timestamp::now() {
        return Err(error_answer(400, "invalid-request", "Past expiration date"));
    }

    if let Some(replace_tag) = root.get("replace_tag")
        && !replace_tag.is_string()
    {
        return Err(error_answer(
            400,
            "invalid-request",
            "replace_tag must be a string",
        ));
    }
    if let Some(clear_pending) = root.get("clear_pending")
        && !clear_pending.is_boolean()
    {
        return Err(error_answer(
            400,
            "invalid-request",
            "clear_pending must be a boolean",
        ));
    }

    let Some(data) = root.get("data").and_then(Value::as_object) else {
        return Err(error_answer(
            400,
            "invalid-request",
            "data must be a JSON object",
        ));
    };
    let data_bytes = Value::Object(data.clone()).to_string().len();
    if data_bytes > MAX_DATA_BYTES_SERVER {
        return Err(error_answer(400, "invalid-request", "Data too large"));
    }
    if data_bytes > MAX_DATA_BYTES_DOCS {
        notes.push(format!(
            "ubuntu_touch data is {data_bytes} bytes (above documented 2048-byte limit)"
        ));
    }
    if let Some(notification) = data.get("notification") {
        let Some(notif) = notification.as_object() else {
            return Err(error_answer(
                400,
                "invalid-request",
                "data.notification must be an object",
            ));
        };
        if let Some(card) = notif.get("card") {
            let Some(card) = card.as_object() else {
                return Err(error_answer(
                    400,
                    "invalid-request",
                    "data.notification.card must be an object",
                ));
            };
            if card
                .get("summary")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                notes.push("ubuntu_touch card missing non-empty summary".to_owned());
            }
        }
    }
    Ok(())
}

fn check_fields(fields: &Map<String, Value>, known: &[&str]) -> Result<(), Answer> {
    if let Some(name) = fields.keys().find(|name| !known.contains(&name.as_str())) {
        return Err(error_answer(
            400,
            "invalid-request",
            &format!("unknown field {name}"),
        ));
    }
    Ok(())
}
