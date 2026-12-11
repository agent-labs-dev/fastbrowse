const $ = id => document.getElementById(id);
const status = (text, cls = '') => { $('status').textContent = text; $('status').className = 'status ' + cls; };
$('go').onclick = () => { $('timeline').innerHTML = ''; window.app.start($('task').value, null); };
$('stop').onclick = () => window.app.stop();
window.app.config().then(c => { $('task').value = c.task || ''; });
window.app.on('status', ({ text, cls }) => status(text, cls));
window.app.on('url', url => { $('url').textContent = url; });
window.app.on('step', ({ step }) => {
  const li = document.createElement('li');
  li.innerHTML = '<span class="n"></span><div><div class="op"></div><div class="why"></div></div>';
  li.querySelector('.n').textContent = step.index;
  li.querySelector('.op').textContent = `${typeof step.operation === 'string' ? step.operation : JSON.stringify(step.operation)} ${step.target ?? ''}`;
  li.querySelector('.why').textContent = `${step.note ?? ''} [${step.outcome}, ${step.duration_ms} ms]`;
  if (step.outcome !== 'ok' && step.outcome !== 'success') li.className = 'refused';
  $('timeline').appendChild(li);
  li.scrollIntoView();
});
window.app.on('ask', ({ text }) => { $('ask').innerHTML = `<div class="ask"><h3>Refused by the gate</h3><div></div><div class="fine">serve has no run/authorize yet: this is read-only in the spike.</div></div>`; $('ask').querySelector('.ask div').textContent = text; });
