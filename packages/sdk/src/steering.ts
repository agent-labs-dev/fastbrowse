// The person's side of a run: text sent while it goes on, read by the driver at its next turn.

import { randomUUID } from 'node:crypto';

import { FastbrowseError } from './errors.ts';

type Send = (steerId: string, text: string) => Promise<void> | void;

/** Where the person's own text for one run is sent. Give it to `run` as `steering`, then call `send` while the run goes on. */
export class Steering {
  #send: Send | undefined;

  /**
   * Send `text` to the run this is given to, as the person's own instruction: the driver reads it at its next
   * turn, and the first step it takes after that turn carries the returned id as its `steer_id`. Rejects when no
   * run is under way, or when the run has ended.
   */
  async send(text: string): Promise<string> {
    if (!this.#send) throw new FastbrowseError('this steering is not attached to a run that is under way');
    const steerId = randomUUID();
    await this.#send(steerId, text);
    return steerId;
  }

  /** @internal Called by the instance that starts the run; not part of the public API. */
  attach(send: Send): () => void {
    this.#send = send;
    return () => {
      if (this.#send === send) this.#send = undefined;
    };
  }
}
