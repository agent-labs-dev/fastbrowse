// The person's side of a run: text sent while it goes on, read by the driver at its next turn.

import { randomUUID } from 'node:crypto';

import { FastbrowseError } from './errors.ts';

type Send = (steerId: string, text: string) => Promise<void> | void;

/** Where the person's own text for one run is sent. Give it to `run` as `steering`, then call `send` while the run goes on. */
export class Steering {
  #send: Send | undefined;

  /**
   * Send `text` to the run this is given to, as the person's own instruction, and resolve with its id. The driver
   * reads it at its next turn, and the first step recorded after that turn lists the id in its `steer_ids`. A steer
   * whose id appears on no step was not read before the run ended, or was read by the turn that ended it, before
   * any step: the run's end is the signal. Rejects when no run is under way, or when the run has ended.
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
