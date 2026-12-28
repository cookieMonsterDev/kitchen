// The backend of the app, as far as the servers under test need one. Clients say themselves what it
// answers them, so that tests can share it: in their `data`, or for the questions that carry none, in
// the `meta` that they were connected with. It keeps the questions for the tests to read.
//
// A client describes an answer with these fields, all optional:
// - `answer`: the JSON to send, `{"result": {}}` by default
// - `extendBySeconds`: puts this time from now into `result.expire_at`
// - `status`: the HTTP status, 200 by default
// - `isSilent`: never answer
// Of several descriptions the first is for the first question of the client, and so on. The last stays.

import { once } from 'node:events';
import { createServer } from 'node:http';

import { secondsFromNow } from './time.js';

const QUESTIONS = new Set(['connect', 'refresh', 'subscribe', 'sub_refresh', 'publish', 'rpc']);
/** The questions without `data` of the client. */
const ANSWERED_BY_META = new Set(['refresh', 'sub_refresh']);

/** Listens on a free port of the interface. */
export async function startBackend(networkInterface) {
  const asked = [];
  const readers = new Set();

  const http = createServer(async (request, response) => {
    const url = new URL(request.url, 'http://backend');
    const question = url.pathname.slice(1);
    if (request.method === 'GET') {
      respondWhenAsked(url.searchParams, response);
      return;
    }
    const chunks = await Array.fromAsync(request);
    if (!QUESTIONS.has(question)) {
      response.writeHead(404).end();
      return;
    }
    const body = JSON.parse(Buffer.concat(chunks).toString());
    const earlier = questionsOf(question, body.client).length;
    asked.push({ question, body, headers: request.headers });
    readers.forEach((read) => read());
    answer(descriptionFor(question, body, earlier), response);
  });

  function questionsOf(question, client) {
    return asked.filter((entry) => entry.question === question && entry.body.client === client);
  }

  // Answers `GET /?question=…&client=…&count=…` once there are so many of these questions.
  function respondWhenAsked(parameters, response) {
    const read = () => {
      const questions = questionsOf(parameters.get('question'), parameters.get('client'));
      if (questions.length >= Number(parameters.get('count'))) {
        readers.delete(read);
        response.end(JSON.stringify(questions));
      }
    };
    readers.add(read);
    response.once('close', () => readers.delete(read));
    read();
  }

  http.listen(0, networkInterface);
  await once(http, 'listening');
  return {
    port: http.address().port,
    stop: () => {
      http.close();
      http.closeAllConnections();
    },
  };
}

function descriptionFor(question, body, earlier) {
  const data = body.b64data ? parsed(Buffer.from(body.b64data, 'base64')) : body.data;
  const described = ANSWERED_BY_META.has(question) ? body.meta?.[question] : data?.backend;
  const descriptions = [described ?? {}].flat();
  return descriptions[Math.min(earlier, descriptions.length - 1)];
}

/** Binary data need not be JSON. */
function parsed(bytes) {
  try {
    return JSON.parse(bytes.toString());
  } catch {
    return undefined;
  }
}

function answer({ answer = { result: {} }, extendBySeconds, status = 200, isSilent }, response) {
  if (isSilent) {
    return;
  }
  if (extendBySeconds !== undefined) {
    answer = { ...answer, result: { ...answer.result, expire_at: secondsFromNow(extendBySeconds) } };
  }
  response.writeHead(status, { 'content-type': 'application/json' }).end(JSON.stringify(answer));
}
