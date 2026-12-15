// The run panel's page. It draws `PanelState` and sends the person's choices to the main process; it holds no secret
// and no browser. Everything a page or a model wrote reaches the DOM as text, never as markup.

import type { Status } from 'fastbrowse';

import type { PanelBridge } from './ipc.ts';
import { type ImagesHeldReason, initial, ledgerLine, type PanelState, reduce, type StepLine } from './panel.ts';

declare global {
  interface Window {
    fastbrowse: PanelBridge;
  }
}

const app = window.fastbrowse;
const $ = <Element extends HTMLElement>(id: string) => document.getElementById(id) as Element;

function el(tag: string, className?: string, text?: string): HTMLElement {
  const node = document.createElement(tag);
  if (className) node.className = className;
  if (text !== undefined) node.textContent = text;
  return node;
}

const HELD: Record<ImagesHeldReason, string> = {
  secret_typed:
    'A secret was typed, so the run reads pages as text. No screenshot or recording is taken until it ends.',
  start_secret:
    'The run holds a secret from the start, so it reads pages as text. No screenshot or recording is taken.',
  address_credential:
    'An address carries a credential, so the run reads pages as text. No screenshot or recording is taken.',
};

interface EndingCopy {
  title: string;
  hint: string;
  tone: 'done' | 'info' | 'alert';
}

/** Each way a run can end, as what it is: the core's status is never shown as another. */
const ENDINGS: Record<Status, EndingCopy> = {
  complete: { title: 'Done', hint: '', tone: 'done' },
  needs_login: {
    title: 'Sign-in needs you',
    hint: 'The tab stays open: sign in on it, then run the task again. The profile keeps the session.',
    tone: 'info',
  },
  needs_input: {
    title: 'The agent has a question',
    hint: 'Run the task again with your answer written into it.',
    tone: 'info',
  },
  blocked: { title: 'Blocked', hint: 'The page stopped the run, and the tab stays open for you.', tone: 'alert' },
  budget_exceeded: {
    title: 'Out of budget',
    hint: 'The run reached a limit and stopped before it was done.',
    tone: 'alert',
  },
  cancelled: { title: 'Stopped', hint: 'The run was stopped before it finished.', tone: 'info' },
  error: { title: 'Error', hint: '', tone: 'alert' },
};

function percent(probability: number | null): string {
  return probability === null ? 'not judged' : `${Math.round(probability * 100)}% likely`;
}

let state: PanelState = initial;

function stepItem(step: StepLine): HTMLElement {
  const item = el('li', step.outcome === 'refused' ? 'refused' : '');
  item.append(el('span', 'n', String(step.index + 1)));
  const body = el('div');
  const target = step.target ? ` ${step.target}` : '';
  body.append(el('span', 'op', step.operation), el('span', '', target));
  const why = [step.note, step.outcome === 'executed' ? null : step.outcome].filter(Boolean).join(' - ');
  if (why) body.append(el('div', 'why', why));
  if (step.outcome === 'refused' && step.refusedBy) {
    const by = step.refusedBy === 'person' ? 'Refused by you.' : 'Refused by the gate.';
    body.append(el('div', 'why', by));
  }
  for (const text of step.followed) body.append(el('div', 'followed', `Followed your note: ${text}`));
  item.append(body);
  return item;
}

function askCard(): HTMLElement | null {
  const { ask, ending } = state;
  if (ask) {
    const { request } = ask;
    const card = el('div', 'ask');
    card.setAttribute('role', 'alertdialog');
    card.setAttribute('aria-label', 'Allow this step?');
    card.append(el('h3', '', 'Allow this step?'));
    card.append(el('p', '', `The agent wants to ${request.operation} ${request.target}.`));
    card.append(el('p', '', request.reason));
    const facts = el('dl');
    facts.append(el('dt', '', 'Cannot be undone'), el('dd', '', percent(request.irreversible)));
    facts.append(el('dt', '', 'Task asked for it'), el('dd', '', percent(request.requested)));
    facts.append(el('dt', '', 'Your task'), el('dd', '', state.task));
    card.append(facts);
    const actions = el('div', 'actions');
    const allow = el('button', 'primary', 'Allow once');
    allow.onclick = () => void app.approve(ask.id, true);
    const refuse = el('button', '', 'Refuse');
    refuse.onclick = () => void app.approve(ask.id, false);
    actions.append(allow, refuse);
    card.append(actions, el('p', 'fine', 'Allowing covers this one step. Refusing tells the agent you did.'));
    return card;
  }
  if (ending) {
    const copy = ENDINGS[ending.status];
    const card = el('div', `ask ${copy.tone === 'alert' ? '' : copy.tone}`.trim());
    card.append(el('h3', '', copy.title));
    if (ending.message) card.append(el('p', '', ending.message));
    if (ending.status === 'error' && ending.retryable) {
      card.append(
        el('p', 'fine', 'A site or a provider was down and nothing changed, so the same run may pass later.'),
      );
    }
    if (copy.hint) card.append(el('p', 'fine', copy.hint));
    const again = el('button', 'primary', 'New run');
    again.onclick = () => {
      state = { ...state, phase: 'idle', ending: null, items: [], imagesHeld: null };
      draw();
    };
    const actions = el('div', 'actions');
    actions.append(again);
    card.append(actions);
    return card;
  }
  return null;
}

function draw(): void {
  const running = state.phase === 'running';
  $('task').textContent = state.task || 'No run yet';
  const status = $('status');
  const ending = state.ending;
  status.textContent = state.ask
    ? 'Needs you'
    : running
      ? `Step ${state.items.filter(item => item.kind === 'step').length}`
      : ending
        ? ENDINGS[ending.status].title
        : 'Ready';
  status.className = `status${state.ask || (ending && ending.status !== 'complete') ? ' wait' : ending ? ' done' : ''}`;
  $('stop').hidden = !running;
  const held = $('held');
  held.hidden = state.imagesHeld === null;
  held.textContent = state.imagesHeld ? HELD[state.imagesHeld] : '';
  const slot = $('ask');
  const card = askCard();
  slot.replaceChildren(...(card ? [card] : []));
  const timeline = $('timeline');
  timeline.replaceChildren(
    ...state.items.map(item => {
      if (item.kind === 'step') return stepItem(item.step);
      const line = el('li', 'you');
      line.append(el('span', 'n'), el('div'));
      (line.lastChild as HTMLElement).append(el('span', 'op', 'You'), el('div', 'why', item.text));
      return line;
    }),
  );
  if (running && !state.ask) {
    const waiting = el('li');
    waiting.append(el('span', 'n'), el('span', 'pending', 'Choosing the next step'));
    timeline.append(waiting);
  }
  timeline.scrollTop = timeline.scrollHeight;
  $('new').hidden = state.phase === 'running' || (state.phase === 'ended' && state.ending !== null);
  $('steerForm').hidden = !running;
  const chips = $('chips');
  chips.replaceChildren(
    ...state.tabs.map(tab => {
      const chip = el('span', `chip${tab.active ? ' active' : ''}`);
      const name = el('button', 'name', tab.title || tab.url || 'New tab');
      name.title = tab.url;
      name.onclick = () => void app.showTab(tab.tabId);
      const close = el('button', '', '×');
      close.setAttribute('aria-label', `Close ${tab.title || 'tab'}`);
      close.onclick = () => void app.closeTab(tab.tabId);
      chip.append(name, close);
      return chip;
    }),
  );
  $('url').textContent = state.tabs.find(tab => tab.active)?.url ?? '';
  if (state.sidecar?.state === 'failed') {
    status.textContent = `fastbrowse failed to start: ${state.sidecar.message ?? ''}`;
    status.className = 'status wait';
  }
}

async function drawSecrets(): Promise<void> {
  const list = $('secretList');
  list.replaceChildren(
    ...(await app.listSecrets()).map(secret => {
      const item = el('li', '', `${secret.name} on ${secret.origins.join(', ')} `);
      const remove = el('button', 'quiet', 'Delete');
      remove.onclick = () => void app.deleteSecret(secret.name).then(drawSecrets);
      item.append(remove);
      return item;
    }),
  );
}

async function drawHistory(): Promise<void> {
  const list = $('historyList');
  const runs = await app.listRuns();
  list.replaceChildren(
    ...(runs.length === 0 ? [el('li', 'fine', 'No runs yet')] : []),
    ...runs.map(run => {
      const item = el('li', 'run');
      item.append(
        el('span', 'task', run.task),
        el(
          'span',
          'fine',
          `${ENDINGS[run.ending.status].title} on ${run.profile}, ${new Date(run.endedAt).toLocaleString()}, ${run.steps === null ? 'steps unknown' : `${run.steps} steps`}`,
        ),
        el('span', 'fine mono', ledgerLine(run.ledger)),
      );
      run.recordings.forEach((_path, index) => {
        const open = el('button', 'quiet', `Recording ${index + 1}`);
        open.onclick = () => void app.openRecording(run.id, index).catch(notice);
        item.append(' ', open);
      });
      return item;
    }),
  );
}

app.onPanel(message => {
  state = reduce(state, message);
  if (message.type === 'ended') void drawHistory();
  if (message.type === 'notice') notice(new Error(message.message));
  draw();
});

/** Say why a call to the main process was rejected, so the person is not left thinking it went through. */
function notice(error: unknown): void {
  const box = $('notice');
  // Electron wraps a rejection as "Error invoking remote method 'x': Error: why"; only the why is the person's.
  box.textContent = (error instanceof Error ? error.message : String(error)).replace(
    /^Error invoking remote method '[^']*': (Error: )?/,
    '',
  );
  box.hidden = false;
}
const clearNotice = () => ($('notice').hidden = true);

$('new').addEventListener('submit', event => {
  event.preventDefault();
  clearNotice();
  app
    .start({
      task: $<HTMLTextAreaElement>('newTask').value,
      profile: $<HTMLInputElement>('newProfile').value,
      authorizeIrreversible: $<HTMLInputElement>('newAuthorize').checked,
      record: $<HTMLInputElement>('newRecord').checked,
      ...($<HTMLInputElement>('newStart').value.trim() ? { start: $<HTMLInputElement>('newStart').value } : {}),
    })
    .catch(notice);
});
$('stop').onclick = () => void app.stop().catch(notice);
$('steerForm').addEventListener('submit', event => {
  event.preventDefault();
  const input = $<HTMLInputElement>('steerInput');
  const text = input.value.trim();
  if (text === '') return;
  clearNotice();
  // The text stays until the main process says the agent was told, so a rejected note is not lost.
  app
    .steer(text)
    .then(() => {
      if (input.value.trim() === text) input.value = '';
    })
    .catch(notice);
});
$('secretForm').addEventListener('submit', event => {
  event.preventDefault();
  const [name, origin, value] = ['secretName', 'secretOrigin', 'secretValue'].map(id => $<HTMLInputElement>(id));
  clearNotice();
  app
    .setSecret(name!.value, [origin!.value], value!.value)
    .then(() => {
      for (const input of [name!, origin!, value!]) input.value = '';
      return drawSecrets();
    })
    .catch(notice);
});
void drawSecrets();
void drawHistory();
draw();
