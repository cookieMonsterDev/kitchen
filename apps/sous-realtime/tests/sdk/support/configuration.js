// The configurations of the servers under test, each described once. Both servers get their own form
// of it. The options of a namespace and of a question to the backend have the names of Centrifugo.

import { createHash } from 'node:crypto';

export const API_KEY = 'sdk-tests-api-key';
export const TOKEN_SECRET = 'sdk-tests-token-secret-of-32-bytes';

const FOR_CLIENTS = { allow_subscribe_for_client: true };
const FOR_EVERYBODY = { ...FOR_CLIENTS, allow_subscribe_for_anonymous: true };
const HISTORY = { history_size: 10, history_ttl: '60s' };

const namespaces = {
  default: { ...FOR_EVERYBODY, allow_publish_for_client: true, allow_publish_for_anonymous: true },
  closed: { ...HISTORY, presence: true },
  users: { ...FOR_CLIENTS, allow_publish_for_client: true },
  members: {
    ...FOR_CLIENTS,
    ...HISTORY,
    presence: true,
    allow_publish_for_subscriber: true,
    allow_history_for_subscriber: true,
    allow_presence_for_subscriber: true,
  },
  limited: { allow_user_limited_channels: true },
  digits: { ...FOR_CLIENTS, channel_regex: '^\\d+$' },
  json: { ...FOR_CLIENTS, allow_publish_for_client: true, publication_data_format: 'json' },
  binary: { ...FOR_CLIENTS, allow_publish_for_client: true, publication_data_format: 'binary' },
  history: { ...FOR_CLIENTS, ...HISTORY, allow_history_for_client: true },
  recovery: { ...FOR_CLIENTS, ...HISTORY, force_recovery: true },
  // Large enough for the largest number of messages of a test.
  stream: {
    ...FOR_CLIENTS,
    history_size: 2000,
    history_ttl: '60s',
    force_recovery: true,
    recovery_max_publication_limit: 2000,
  },
  capped: { ...FOR_CLIENTS, ...HISTORY, force_recovery: true, recovery_max_publication_limit: 3 },
  positions: { ...FOR_CLIENTS, ...HISTORY, force_positioning: true },
  recoverable: { ...FOR_CLIENTS, ...HISTORY, allow_recovery: true },
  presence: {
    ...FOR_CLIENTS,
    presence: true,
    join_leave: true,
    force_push_join_leave: true,
    allow_presence_for_client: true,
  },
  joins: { ...FOR_CLIENTS, presence: true, join_leave: true, allow_presence_for_client: true },
  asked: {
    ...HISTORY,
    subscribe_proxy_enabled: true,
    publish_proxy_enabled: true,
    sub_refresh_proxy_enabled: true,
    presence: true,
    allow_presence_for_subscriber: true,
    allow_history_for_subscriber: true,
  },
  personal: { ...HISTORY, force_recovery: true },
};

const QUESTIONS_ABOUT_CHANNELS = {
  subscribe: { include_connection_meta: true },
  publish: { include_connection_meta: true },
  sub_refresh: { include_connection_meta: true },
};

/** Anonymous clients may come, and tokens say who the others are. */
export const MAIN = {
  allowAnonymous: true,
  // Some tests send as fast as they can. Centrifugo has no such limit by default.
  maxCommandsPerSecond: 1_000_000,
  namespaces,
  personalNamespace: 'personal',
  backend: { ...QUESTIONS_ABOUT_CHANNELS, rpc: { include_connection_meta: true } },
};

/** Without a token nobody gets in. Finds silent clients fast, and trusts the pages of one site. */
export const STRICT = {
  allowAnonymous: false,
  namespaces: { default: namespaces.default },
  allowedOrigins: ['https://*.example.com'],
  pingIntervalSeconds: 2,
  pongTimeoutSeconds: 1,
};

/** The backend decides who gets in and for how long. Payloads go to it and come back in base64. */
export const ASKING = {
  allowAnonymous: false,
  namespaces,
  backend: {
    connect: {
      http_headers: ['X-From-Transport'],
      emulated_headers: ['X-From-Client'],
      http: { static_headers: { 'X-From-Server': 'static' } },
    },
    refresh: { include_connection_meta: true },
    ...QUESTIONS_ABOUT_CHANNELS,
    rpc: { binary_encoding: true },
  },
};

export function forCentrifugo(configuration, backendUrl) {
  const { default: withoutNamespace, ...others } = configuration.namespaces;
  const question = (name) => {
    const options = configuration.backend?.[name];
    return options && { enabled: true, endpoint: `${backendUrl}/${name}`, ...options };
  };
  const { enabled, ...rpc } = question('rpc') ?? {};
  return {
    log: { level: 'debug' },
    usage_stats: { disabled: true },
    health: { enabled: true },
    http_api: { key: API_KEY },
    http_stream: { enabled: true },
    sse: { enabled: true },
    client: {
      allow_anonymous_connect_without_token: configuration.allowAnonymous,
      allowed_origins: configuration.allowedOrigins,
      token: { hmac_secret_key: TOKEN_SECRET },
      ping_interval: seconds(configuration.pingIntervalSeconds),
      pong_timeout: seconds(configuration.pongTimeoutSeconds),
      proxy: { connect: question('connect'), refresh: question('refresh') },
      // Centrifugo looks for expired subscriptions at this interval.
      presence_update_interval: '1s',
      subscribe_to_user_personal_channel: configuration.personalNamespace && {
        enabled: true,
        personal_channel_namespace: configuration.personalNamespace,
      },
    },
    channel: {
      without_namespace: withoutNamespace,
      namespaces: Object.entries(others).map(([name, options]) => ({ name, ...options })),
      proxy: Object.fromEntries(
        Object.keys(QUESTIONS_ABOUT_CHANNELS).map((name) => {
          const { enabled, ...options } = question(name) ?? {};
          return [name, enabled && options];
        }),
      ),
    },
    rpc: enabled && { proxy: rpc, without_namespace: { proxy_enabled: true } },
  };
}

/** The variables without their prefix `SOUS_REALTIME_`. */
export function forSousRealtime(configuration, backendUrl) {
  const questions = Object.entries(configuration.backend ?? {});
  const backend = questions.map(([name, options]) => [name, { endpoint: `${backendUrl}/${name}`, ...options }]);
  return {
    LOG: 'debug',
    MAX_COMMANDS_PER_SECOND: configuration.maxCommandsPerSecond,
    MAX_USER_COMMANDS_PER_SECOND: configuration.maxCommandsPerSecond,
    API_KEYS: tables({ tests: { secret_sha256: createHash('sha256').update(API_KEY).digest('hex') } }),
    ALLOW_ANONYMOUS: configuration.allowAnonymous,
    ALLOWED_ORIGINS: configuration.allowedOrigins?.join(' '),
    TOKEN_HMAC_SECRET: TOKEN_SECRET,
    PING_INTERVAL_SECONDS: configuration.pingIntervalSeconds,
    PONG_TIMEOUT_SECONDS: configuration.pongTimeoutSeconds,
    PERSONAL_CHANNEL_NAMESPACE: configuration.personalNamespace,
    NAMESPACES: tables(configuration.namespaces),
    BACKEND: tables(Object.fromEntries(backend)),
  };
}

function seconds(number) {
  return number && `${number}s`;
}

/** A TOML document with one table for each entry. */
function tables(entries) {
  return Object.entries(entries)
    .map(([name, options]) => `[${name}]\n${pairs(options).join('\n')}\n`)
    .join('\n');
}

function pairs(options) {
  return Object.entries(options).map(([name, value]) => `${JSON.stringify(name)} = ${toml(value)}`);
}

// Strings, numbers, booleans and arrays of them look the same in JSON.
function toml(value) {
  const isTable = typeof value === 'object' && !Array.isArray(value);
  return isTable ? `{ ${pairs(value).join(', ')} }` : JSON.stringify(value);
}
