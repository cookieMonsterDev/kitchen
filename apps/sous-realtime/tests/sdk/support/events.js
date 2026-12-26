import { EventEmitter, once } from 'node:events';
import { isDeepStrictEqual } from 'node:util';

import { PATIENCE_MS, within } from './time.js';

const CLIENT_EVENTS = [
  ...['connecting', 'connected', 'disconnected', 'error', 'message'],
  ...['subscribing', 'subscribed', 'unsubscribed', 'publication', 'join', 'leave'],
];

/**
 * Keeps all events of a client or a subscription of the SDK, so that a test can ask for them in any
 * order and misses none.
 */
export class Events {
  #label;
  #unread = new Map(CLIENT_EVENTS.map((name) => [name, []]));
  #log = [];
  /** Tells everybody who waits that there is a new event. */
  #arrivals = new EventEmitter().setMaxListeners(0);

  constructor(emitter, label) {
    this.#label = label;
    for (const [name, unread] of this.#unread) {
      emitter.on(name, (context) => {
        this.#log.push(summary(name, context));
        unread.push(context);
        this.#arrivals.emit('arrival');
      });
    }
  }

  /**
   * The next event with this name that was not read before, of one channel if there is one. Fails at
   * once when the event `unless` has come, after which there is nothing more to wait for.
   */
  async next(name, { channel, unless, milliseconds = PATIENCE_MS } = {}) {
    const unread = this.#unread.get(name);
    const arrival = async () => {
      while (true) {
        const index = unread.findIndex((context) => channel === undefined || context.channel === channel);
        if (index >= 0) {
          return unread.splice(index, 1)[0];
        }
        if (unless && this.#unread.get(unless).length > 0) {
          throw new Error(`no ${this.#describe(name)}`);
        }
        await once(this.#arrivals, 'arrival');
      }
    };
    return within(arrival(), () => this.#describe(name), milliseconds);
  }

  /** The code and reason of the next event with this name, such as `3500 invalid token`. */
  async nextCode(name, options) {
    return codeOf(await this.next(name, options));
  }

  async take(name, count) {
    const events = [];
    while (events.length < count) {
      events.push(await this.next(name));
    }
    return events;
  }

  /** The events with this name that came and were not read. */
  unread(name) {
    return [...this.#unread.get(name)];
  }

  #describe(name) {
    return `"${name}" of ${this.#label}, so far: ${this.#log.slice(-20).join(', ') || 'nothing'}`;
  }
}

/** The latest state of something, for which a test can wait. */
export class Latest {
  #label;
  #states = [];
  #changes = new EventEmitter();

  constructor(label) {
    this.#label = label;
  }

  set(state) {
    this.#states.push(state);
    this.#changes.emit('change');
  }

  /** Waits until the state is this one, now or later. */
  async until(expected) {
    const change = async () => {
      while (!isDeepStrictEqual(this.#states.at(-1), expected)) {
        await once(this.#changes, 'change');
      }
    };
    const describe = () => {
      const last = this.#states.slice(-5).map((state) => JSON.stringify(state));
      return `${this.#label} to be ${JSON.stringify(expected)}, last: ${last.join(', ')}`;
    };
    await within(change(), describe);
  }
}

/** The code and reason of an event or an error, such as `103 permission denied`. */
export function codeOf({ code, reason, message }) {
  return `${code} ${reason ?? message}`;
}

function summary(name, context) {
  const explanation = context?.error ?? context;
  return explanation?.code === undefined ? name : `${name} (${codeOf(explanation)})`;
}
