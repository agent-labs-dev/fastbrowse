// The run's own scripts in the page's world. Every page read runs in an isolated world of its own (snapshot.js), on
// built-ins the page cannot replace: Salesforce's LWC replaces getRootNode, contains and frameElement in its world, and
// reading through them ended every read of such a page (#1780). What only this world can see or do stays here:
// wrapping the page's own timers and message ports, so a settle knows the work an action's input started; the action
// numbering that work is filed under; and the facts about elements that live in this world alone (the listeners Chrome
// reports to this world, React's props, an `onclick` a script set, a custom element's properties).
//
// The read world asks over a synchronous event pair whose names the run draws at random (`ask`, `reply`): it
// dispatches `ask` with a JSON question as its detail on the element or document it is about, and this world answers
// with a `reply` event dispatched on the same target, which the asker hears there. A string detail crosses worlds and
// an object does not. The witness is registered on the window, capturing, before any page script runs, and stops the
// event there, so no page listener hears a question. Everything it calls is a built-in taken before the page's scripts
// ran. Its answers are page data, as the page's own DOM is: nothing that gates authorization or a secret reads them.
// biome-ignore format: session.rs appends arguments to this parenthesized expression.
((mode, ask, reply, own) => {
  if (!own.installed) {
    own.installed = true;
    const registry = (window.__fastbrowse ||= {});
    const apply = Reflect.apply;
    const { stopImmediatePropagation, composedPath } = Event.prototype;
    const eventType = Object.getOwnPropertyDescriptor(Event.prototype, 'type').get;
    const detailOf = Object.getOwnPropertyDescriptor(CustomEvent.prototype, 'detail').get;
    const dispatch = EventTarget.prototype.dispatchEvent;
    const listen = EventTarget.prototype.addEventListener;
    const frameDocument = Object.getOwnPropertyDescriptor(HTMLIFrameElement.prototype, 'contentDocument').get;
    const unlisten = EventTarget.prototype.removeEventListener;
    const NativeCustomEvent = CustomEvent;
    const NativeEvent = Event;
    const NativeEventTarget = EventTarget;
    const { parse, stringify } = JSON;
    const isArray = Array.isArray;
    const { keys, setPrototypeOf } = Object;
    const startsWith = String.prototype.startsWith;
    const now = performance.now.bind(performance);
    const connected = Object.getOwnPropertyDescriptor(Node.prototype, 'isConnected').get;
    const NativeWeakRef = WeakRef;
    const { deref } = WeakRef.prototype;
    const { get: mapGet, set: mapSet, delete: mapDelete } = Map.prototype;
    // Kept for the autoconsent bundle, which runs in this world and must not hold a settle with its own waits.
    registry.nativeSetTimeout ||= window.setTimeout.bind(window);
    registry.nativeClearTimeout ||= window.clearTimeout.bind(window);
    registry.nativeRequestAnimationFrame ||= window.requestAnimationFrame.bind(window);
    registry.nativeCancelAnimationFrame ||= window.cancelAnimationFrame.bind(window);
    // A click can schedule its first write after the next frame. Only work descended from the current action's input
    // holds a settle: unrelated page timers must not charge an idle click the whole deadline, and a loop an earlier
    // action started (a poll that reschedules itself, an animation frame chain) belongs to that action, so it must not
    // hold every later one. `action` numbers the run's actions: the first input after a read opens the next one.
    if (!registry.pendingWork) {
      registry.pendingWork = new Set();
      registry.action = 0;
      // The action whose input the running task descends from, or null. It lasts to the next task, so the promise
      // reactions and observer callbacks the task queued count as its work too. `turnInFrame` says the task is a frame
      // callback.
      registry.turn = null;
      registry.turnInFrame = false;
      let turns = 0;
      registry.inputTurn = (action, inFrame = false) => {
        registry.turn = action;
        registry.turnInFrame = inFrame;
        const current = ++turns;
        registry.nativeSetTimeout(() => {
          if (current === turns) registry.turn = null;
        }, 0);
      };
      // Whether the current action has work that runs before `deadline`, a `performance.now()` time. A timer cannot run
      // before its delay, so one due later cannot change what a settle bounded by `deadline` reads. A frame callback that
      // asks for the next frame is the page drawing, which never has to end: it holds only while `drawing`, which the
      // settle answers as it does for mutations, by its quiet window.
      registry.pendingBefore = (deadline, drawing) => {
        for (const work of registry.pendingWork)
          if (work.action === registry.action && work.due <= deadline && (drawing || !work.nextFrame)) return true;
        return false;
      };
      // `delayed` says whether the second argument is a delay: a frame callback is due at the next frame.
      const wrap = (schedule, cancel, delayed) => {
        const pending = new Map();
        const start = (callback, ...args) => {
          if (registry.turn === null || typeof callback !== 'function') return schedule(callback, ...args);
          // Web IDL converts a timer delay to a signed long. Convert once: an object's valueOf can change the page
          // or return another delay on a second call, so tracking and Chrome must receive the same number.
          if (delayed && args.length) args[0] = +args[0] | 0;
          const work = {
            action: registry.turn,
            due: performance.now() + (delayed ? Math.max(0, args[0] || 0) : 0),
            nextFrame: !delayed && registry.turnInFrame,
          };
          registry.pendingWork.add(work);
          let id;
          try {
            id = schedule(function (...values) {
              pending.delete(id);
              registry.pendingWork.delete(work);
              registry.inputTurn(work.action, !delayed);
              return Reflect.apply(callback, this, values);
            }, ...args);
          } catch (error) {
            registry.pendingWork.delete(work);
            throw error;
          }
          pending.set(id, work);
          return id;
        };
        const stop = id => {
          const key = delayed ? +id | 0 : +id >>> 0;
          registry.pendingWork.delete(pending.get(key));
          pending.delete(key);
          return cancel(key);
        };
        return [start, stop];
      };
      [window.setTimeout, window.clearTimeout] = wrap(registry.nativeSetTimeout, registry.nativeClearTimeout, true);
      // HTML timers share one handle map, so clearInterval can cancel a setTimeout too.
      window.clearInterval = window.clearTimeout;
      [window.requestAnimationFrame, window.cancelAnimationFrame] = wrap(
        registry.nativeRequestAnimationFrame,
        registry.nativeCancelAnimationFrame,
        false,
      );
      // React's scheduler runs the update a click starts, and the client-side navigation a router begins with it, in
      // a task it posts through a MessageChannel rather than a timer. A settle that held only timers and frames answered
      // before such a navigation began, so the run read the page it was leaving beside a screenshot of the next one,
      // and Jev took the mismatch for a site failure (#1336). A message posted in an action's turn is that action's work
      // until the port it was posted to delivers it, and the delivery is a turn of the same action. A port sent to
      // another context delivers there, never here, so a transferred port's messages stop holding a settle.
      const NativeChannel = window.MessageChannel;
      if (NativeChannel) {
        const peers = new WeakMap();
        // Each port's undelivered messages in the order they were posted: the work of the action each was posted in, or
        // null for one posted outside any action's turn. Every post is listed because every delivery takes the oldest:
        // a list of action posts alone handed a background message's delivery the click's entry, and the settle answered
        // before the click's render.
        const inboxes = new WeakMap();
        const deliver = event => {
          const work = inboxes.get(event.currentTarget)?.shift();
          if (!work) return;
          registry.pendingWork.delete(work);
          registry.inputTurn(work.action);
        };
        // A port that closes or leaves for another context delivers nothing more here, so what waits at it is no one's
        // work, and later posts to it are not tracked.
        const forget = port => {
          for (const work of inboxes.get(port) ?? []) if (work) registry.pendingWork.delete(work);
          inboxes.delete(port);
          peers.delete(port);
        };
        const listen = EventTarget.prototype.addEventListener;
        window.MessageChannel = class MessageChannel extends NativeChannel {
          constructor() {
            super();
            peers.set(this.port1, this.port2);
            peers.set(this.port2, this.port1);
            for (const port of [this.port1, this.port2]) {
              inboxes.set(port, []);
              // Registered before the page can set its own handler, so the delivery's turn is open when it runs.
              listen.call(port, 'message', deliver);
            }
          }
        };
        // The transfer list in `args[at]`, read once and handed to Chrome as read: an options getter or an iterable can
        // change the page or answer differently on a second read, so the ports tracked must be the ports sent. `list`
        // says the argument may be the list itself, which Chrome takes when it is iterable; `keys` names the options
        // members Chrome reads, in its order, or is empty where only a list is taken.
        const transferred = (args, at, list, keys) => {
          const given = args[at];
          if (given === null || typeof given !== 'object') return undefined;
          const iterable = value =>
            value !== null && typeof value === 'object' && typeof value[Symbol.iterator] === 'function';
          if (list && iterable(given)) return (args[at] = [...given]);
          if (!keys.length) return undefined;
          const options = {};
          for (const key of keys) {
            const value = given[key];
            if (value !== undefined) options[key] = key === 'transfer' && iterable(value) ? [...value] : value;
          }
          args[at] = options;
          return options.transfer;
        };
        // Run only once Chrome has sent the message: a send that throws, such as a DataCloneError, leaves the ports here.
        const away = list => {
          if (Array.isArray(list)) for (const port of list) if (inboxes.has(port)) forget(port);
        };
        const nativeClose = MessagePort.prototype.close;
        MessagePort.prototype.close = function () {
          const peer = peers.get(this);
          forget(this);
          // Closing a sender stops new posts, but its peer can still deliver messages already queued there.
          if (peer) peers.delete(peer);
          return Reflect.apply(nativeClose, this, arguments);
        };
        const nativePost = MessagePort.prototype.postMessage;
        MessagePort.prototype.postMessage = function () {
          const args = [...arguments];
          const list = transferred(args, 1, true, ['transfer']);
          const result = Reflect.apply(nativePost, this, args);
          away(list);
          const inbox = inboxes.get(peers.get(this));
          if (inbox) {
            const work =
              registry.turn === null ? null : { action: registry.turn, due: performance.now(), nextFrame: false };
            if (work) registry.pendingWork.add(work);
            inbox.push(work);
          }
          return result;
        };
        for (const target of [window, window.Worker?.prototype, window.ServiceWorker?.prototype]) {
          const post = target?.postMessage;
          if (typeof post !== 'function') continue;
          target.postMessage = function () {
            const args = [...arguments];
            // window.postMessage(message, targetOrigin, transfer) takes a list third, and (message, options) options
            // second; a worker takes a list or options second.
            const list =
              target !== window
                ? transferred(args, 1, true, ['transfer'])
                : args.length > 2
                  ? transferred(args, 2, true, [])
                  : transferred(args, 1, false, ['targetOrigin', 'transfer']);
            const result = Reflect.apply(post, this, args);
            away(list);
            return result;
          };
        }
      }
    }
    // `quiet` is set by a read and cleared by input, so the first input since a read is a new action's. A read asks
    // `read` with the input it is about to describe, and a same-origin frame's input reaches here as `input` from the
    // read world, which hears that frame's window. Installed at document start, it stands for the read world's own
    // look then, which can run before this world answers: a document's text written as it loads, with no input since,
    // is its own, as a timer's text is. Missing it left the loading page's body counted as the run's change, so a
    // button outside every card turned stale when the page drew anything beside it.
    registry.quiet = mode === 'install';
    registry.lastInput = 0;
    const input = (type, trusted) => {
      // Filling a field dispatches input and change, but a page's synthetic click is background work.
      if (!trusted && type !== 'input' && type !== 'change') return;
      if (registry.quiet) registry.action++;
      registry.inputTurn(registry.action);
      registry.quiet = false;
      registry.lastInput = now();
    };
    // Chrome can deliver release in a later task than press, after the press's input turn has ended. `beforeinput`
    // comes before `input`, and an editor such as ProseMirror or Tiptap updates its model and can schedule its
    // debounced change there; that work is the action's, even though the later `input` events are not.
    const heard = event => input(apply(eventType, event, []), event.isTrusted);
    const INPUT = [
      'pointerdown', 'pointerup', 'mousedown', 'mouseup', 'click', 'auxclick', 'dblclick',
      'keydown', 'keyup', 'keypress', 'submit', 'beforeinput', 'input', 'change', 'wheel', 'scroll',
    ];
    // What an answer is built of has no prototype: `JSON.stringify` calls a `toJSON` it inherits, and one the page
    // defined for arrays sent the event types as one string, where a search for `click` found `dblclick`.
    const list = () => setPrototypeOf([], null);
    // The event types Chrome's `getEventListeners` finds a listener for on `e`. React 17+ attaches no listener to an
    // element: its root hears every event and calls the handler the element's current props name, which it keeps on a
    // `__reactProps$<id>` expando (`__reactEventHandlers$<id>` before 17), React's own record of the handlers it will
    // call.
    const listens = e => {
      let listeners = null;
      try {
        listeners = own.listeners?.(e);
      } catch {}
      const types = list();
      if (!listeners) return types;
      const found = keys(listeners);
      for (let i = 0; i < found.length; i++) {
        const handlers = listeners[found[i]];
        if (isArray(handlers) && handlers.length) types[types.length] = found[i];
      }
      return types;
    };
    const reactProps = (e, names) => {
      const found = keys(e);
      for (let i = 0; i < found.length; i++) {
        if (!apply(startsWith, found[i], ['__reactProps$']) && !apply(startsWith, found[i], ['__reactEventHandlers$']))
          continue;
        const props = e[found[i]];
        if (!props) return false;
        for (let j = 0; j < names.length; j++) if (typeof props[names[j]] === 'function') return true;
        return false;
      }
      return false;
    };
    // A property as JSON carries it: a function as a mark that one is there, and any other object, or a bigint or symbol,
    // as nothing, as no read takes one from here.
    const property = (e, name) => {
      const value = e?.[name];
      switch (typeof value) {
        case 'function': return { __proto__: null, function: true };
        case 'string': case 'number': case 'boolean': return { __proto__: null, value };
      }
      return value === null ? { __proto__: null, value } : { __proto__: null };
    };
    const facts = (e, names) => ({
      __proto__: null, listens: listens(e), react: reactProps(e, names), onclick: property(e, 'onclick'),
    });
    // The elements the read world has asked about, by the number each was answered with, so a later look asks about all
    // of them in one crossing: a crossing each was a third of an unchanged calendar's read. Held weakly, as an element
    // the page dropped is never asked again.
    const asked = new Map();
    const forgotten = new FinalizationRegistry(number => apply(mapDelete, asked, [number]));
    const remember = FinalizationRegistry.prototype.register;
    let numbered = 0;
    const answer = (question, target) => {
      switch (question[0]) {
        // null until the evaluate with the command line API has handed over `getEventListeners`.
        case 'ready': return 'listeners' in own ? Boolean(own.listeners) : null;
        // All a look asks of one element, and the number that asks it again.
        case 'element': {
          const number = ++numbered;
          apply(mapSet, asked, [number, new NativeWeakRef(target)]);
          apply(remember, forgotten, [target, number]);
          return { __proto__: null, facts: facts(target, question[1]), number };
        }
        // The same of every element numbered, null for one this world no longer holds or that left the document, whose
        // own question would not reach here either.
        case 'elements': {
          const found = list();
          const numbers = question[2];
          for (let i = 0; i < numbers.length; i++) {
            const ref = apply(mapGet, asked, [numbers[i]]);
            const e = ref && apply(deref, ref, []);
            found[i] = e && apply(connected, e, []) ? facts(e, question[1]) : null;
          }
          return found;
        }
        // Names after the first are read off the object before them, as `target` is off `form`.
        case 'property': {
          let owner = target;
          for (let i = 1; i < question.length - 1; i++) owner = owner?.[question[i]];
          return property(owner, question[question.length - 1]);
        }
        case 'has': {
          for (let i = 1; i < question.length; i++) if (question[i] in target) return true;
          return false;
        }
        case 'read': {
          const quiet = registry.quiet;
          registry.quiet = true;
          return quiet;
        }
        case 'input': return input(question[1], question[2]), true;
        case 'lastInput': return registry.lastInput;
        case 'pending': return registry.pendingBefore(question[1], question[2]);
        // Reaching a frame's document from this world is what makes Chrome create the frame's own page world.
        case 'reach': return apply(frameDocument, target, []) !== null;
      }
      return null;
    };
    const witness = event => {
      apply(stopImmediatePropagation, event, []);
      const target = apply(composedPath, event, [])[0];
      const question = apply(detailOf, event, []);
      let detail = '{"answer":null}';
      // Reading an element runs the page's getters, and `window.event` names the event being handled to them: the
      // question's, whose secret name is all it takes to ask one. So it is answered inside an event of no name on a
      // target of its own, which is the one they see.
      const booth = new NativeEventTarget();
      apply(listen, booth, ['', () => {
        try {
          detail = stringify({ __proto__: null, answer: answer(parse(question), target) });
        } catch {}
      }]);
      apply(dispatch, booth, [new NativeEvent('')]);
      apply(dispatch, target, [new NativeCustomEvent(reply, { __proto__: null, detail })]);
    };
    // `document.open()` removes every listener on the document and its window but keeps the window's scripts, this one
    // among them, so each call registers them again. A listener already there is not added twice.
    own.listen = () => {
      for (let i = 0; i < INPUT.length; i++) apply(listen, window, [INPUT[i], heard, true]);
      apply(listen, window, [ask, witness, true]);
    };
    // A document whose scripts are disabled (a CSP sandbox without allow-scripts) runs code an evaluate sends here but
    // none of this world's listeners, so the witness never answers, and no listener of the page's own can run either.
    // The read world's listeners still run, so this world tells it so with an event of its own on the document, which
    // the read world then reads as having no listener API rather than leaving it unread on every look.
    own.reportSilence = () => {
      let runs = false;
      const probe = () => {
        runs = true;
      };
      apply(listen, window, [reply, probe]);
      try {
        apply(dispatch, window, [new NativeCustomEvent(reply)]);
      } finally {
        apply(unlisten, window, [reply, probe]);
      }
      if (!runs) apply(dispatch, document, [new NativeCustomEvent(`${reply}:silent`)]);
    };
  }
  own.listen();
  // Chrome's `getEventListeners` exists only in an evaluate with the command line API, so that evaluate (this mode,
  // once per document) hands it over, where the page cannot reach it. A page that defines a global of that name
  // answers for its own elements, as its cursor and `onclick` do. Read from `window`, which a page cannot redefine:
  // Salesforce's sandbox points its frame's `globalThis` at the page's window, where the API is not lent.
  if (mode === 'listeners') {
    const read = window.getEventListeners;
    own.listeners = typeof read === 'function' ? read : null;
    own.reportSilence();
  }
  return 0;
})
