// The configurations of the servers under test, each described once with the settings of
// sous-realtime, and translated for Centrifugo.

import { createHash } from 'node:crypto';

export const API_KEY = 'sdk-tests-api-key';
export const TOKEN_SECRET = 'sdk-tests-token-secret-of-32-bytes';

const HISTORY = { history_size: 10, history_ttl: '60s' };

const namespaces = {
  default: { subscribe: 'everyone', publish: 'everyone' },
  closed: { ...HISTORY, presence: true },
  users: { subscribe: 'users', publish: 'users' },
  members: {
    ...HISTORY,
    subscribe: 'users',
    publish: 'subscribers',
    read_history: 'subscribers',
    read_presence: 'subscribers',
    presence: true,
  },
  limited: { user_limited_channels: true },
  digits: { subscribe: 'users', name_pattern: '^\\d+$' },
  json: { subscribe: 'users', publish: 'users', data_format: 'json' },
  binary: { subscribe: 'users', publish: 'users', data_format: 'binary' },
  history: { ...HISTORY, subscribe: 'users', read_history: 'users' },
  recovery: { ...HISTORY, subscribe: 'users' },
  unrecoverable: { ...HISTORY, subscribe: 'users', recovery: false },
  // Large enough for the largest number of messages of a test.
  stream: { subscribe: 'users', history_size: 2000, history_ttl: '60s', max_recovered: 2000 },
  capped: { ...HISTORY, subscribe: 'users', max_recovered: 3 },
  presence: { subscribe: 'users', read_presence: 'users', presence: true, join_leave: 'always' },
  joins: { subscribe: 'users', read_presence: 'users', presence: true, join_leave: 'requested' },
  asked: {
    ...HISTORY,
    subscribe: 'backend',
    publish: 'backend',
    read_history: 'subscribers',
    read_presence: 'subscribers',
    backend_renews_subscriptions: true,
    recovery: false,
    presence: true,
  },
  personal: HISTORY,
  // Centrifugo has nothing like this, and gets the namespace without it.
  'activity-tests': {
    subscribe: 'everyone',
    activity: {
      scan: { lifetime: '1s' },
      repair: { lifetime: '60s', min_interval: '30s', max_data_bytes: 9, max_listed: 2 },
    },
  },
};

const QUESTIONS_ABOUT_CHANNELS = {
  subscribe: { include_meta: true },
  publish: { include_meta: true },
  sub_refresh: { include_meta: true },
};

/** Anonymous clients may come, and tokens say who the others are. */
export const MAIN = {
  allowAnonymous: true,
  // Some tests send as fast as they can. Centrifugo has no such limit by default.
  maxCommandsPerSecond: 1_000_000,
  namespaces,
  personalNamespace: 'personal',
  statuses: ['ready', 'busy'],
  watchStatuses: 'everyone',
  backend: { ...QUESTIONS_ABOUT_CHANNELS, rpc: { include_meta: true } },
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
  statuses: ['ready'],
  watchStatuses: 'backend',
  backend: {
    connect: {
      forward_headers: ['X-From-Transport'],
      forward_claimed_headers: ['X-From-Client'],
      headers: { 'X-From-Server': 'static' },
    },
    refresh: { include_meta: true },
    ...QUESTIONS_ABOUT_CHANNELS,
    rpc: { base64: true },
  },
};

/** The options of Centrifugo that let the same clients do something. */
const OPTIONS_OF_CENTRIFUGO = {
  nobody: () => [],
  subscribers: (action) => [`allow_${action}_for_subscriber`],
  users: (action) => [`allow_${action}_for_client`],
  everyone: (action) => [`allow_${action}_for_client`, `allow_${action}_for_anonymous`],
  backend: (action) => [`${action}_proxy_enabled`],
};

function namespaceOfCentrifugo(namespace) {
  const { join_leave = 'never', recovery = true } = namespace;
  const access = {
    subscribe: namespace.subscribe,
    publish: namespace.publish,
    history: namespace.read_history,
    presence: namespace.read_presence,
  };
  const allowed = Object.entries(access).flatMap(([action, who = 'nobody']) => OPTIONS_OF_CENTRIFUGO[who](action));
  return {
    ...Object.fromEntries(allowed.map((option) => [option, true])),
    allow_user_limited_channels: namespace.user_limited_channels,
    channel_regex: namespace.name_pattern,
    publication_data_format: namespace.data_format,
    history_size: namespace.history_size,
    history_ttl: namespace.history_ttl,
    force_recovery: recovery && 'history_size' in namespace,
    recovery_max_publication_limit: namespace.max_recovered,
    presence: namespace.presence,
    join_leave: join_leave !== 'never',
    force_push_join_leave: join_leave === 'always',
    sub_refresh_proxy_enabled: namespace.backend_renews_subscriptions,
  };
}

function questionOfCentrifugo(url, options) {
  return {
    enabled: true,
    endpoint: url,
    http_headers: options.forward_headers,
    emulated_headers: options.forward_claimed_headers,
    http: options.headers && { static_headers: options.headers },
    include_connection_meta: options.include_meta,
    binary_encoding: options.base64,
  };
}

export function forCentrifugo(configuration, backendUrl) {
  const { default: withoutNamespace, ...others } = configuration.namespaces;
  const question = (name) => {
    const options = configuration.backend?.[name];
    return options && questionOfCentrifugo(`${backendUrl}/${name}`, options);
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
      without_namespace: namespaceOfCentrifugo(withoutNamespace),
      namespaces: Object.entries(others).map(([name, options]) => ({ name, ...namespaceOfCentrifugo(options) })),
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
  const backend = questions.map(([name, options]) => [name, { url: `${backendUrl}/${name}`, ...options }]);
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
    STATUSES: configuration.statuses?.join(','),
    STATUS_OFFLINE_DELAY_SECONDS: configuration.statuses && 1,
    WATCH_STATUSES: configuration.watchStatuses,
    STATUS_WEBHOOKS: configuration.webhooks && Boolean(configuration.statuses),
    WEBHOOK_URL: configuration.webhooks?.url,
    WEBHOOK_SECRETS: configuration.webhooks?.secrets.join(' '),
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
