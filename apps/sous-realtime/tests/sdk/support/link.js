import { once } from 'node:events';
import { connect, createServer } from 'node:net';

/** The network between a client and a node, which a test can break. */
export class Link {
  #server;
  #address;
  #connections = new Set();
  #isDown = false;

  /** Leads to the address until the test ends. */
  static async to(address, t) {
    const link = new Link();
    link.#address = address;
    link.#server = createServer((client) => link.#join(client));
    link.#server.listen(0, '127.0.0.1');
    await once(link.#server, 'listening');
    t.after(() => {
      link.cut();
      link.#server.close();
    });
    return link;
  }

  get address() {
    return `127.0.0.1:${this.#server.address().port}`;
  }

  /** Ends all connections and lets no new ones through. */
  cut() {
    this.#isDown = true;
    for (const { client, node } of this.#connections) {
      client.destroy();
      node.destroy();
    }
  }

  /** Lets connections through again, to another node if there is an address. */
  repair(address = this.#address) {
    this.#address = address;
    this.#isDown = false;
  }

  /** Lets nothing more through to the client, without ending its connection. */
  silenceNode() {
    this.#connections.forEach(({ node }) => node.unpipe().pause());
  }

  /** Lets nothing more through to the node, without ending the connection of the client. */
  silenceClient() {
    this.#connections.forEach(({ client }) => client.unpipe().pause());
  }

  #join(client) {
    if (this.#isDown) {
      client.destroy();
      return;
    }
    const [host, port] = this.#address.split(':');
    const node = connect(Number(port), host);
    const connection = { client, node };
    this.#connections.add(connection);
    for (const [from, to] of [
      [client, node],
      [node, client],
    ]) {
      from.setNoDelay(true);
      from.pipe(to);
      from.on('error', () => to.destroy());
      from.on('close', () => {
        to.destroy();
        this.#connections.delete(connection);
      });
    }
  }
}
