const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)');
const editBenchmark = document.querySelector('#single-edit-p95');
const syncDelay = Number(editBenchmark.dataset.milliseconds);
const truncationGrace = 30;
const workspaces = document.querySelectorAll('[data-workspace]');
const workspaceSwitch = document.querySelector('.workspace-switch');

function showWorkspace(selected) {
  for (const workspace of workspaces) workspace.hidden = workspace.id !== selected;
}

function initializeWorkspace(workspace) {
  const status = workspace.querySelector('[role="status"]');
  const speed = workspace.querySelector('.peer-speed');
  const link = workspace.querySelector('.peer-link');
  const mascot = link.querySelector('.peer-mascot');
  const files = Array.from(workspace.querySelectorAll('.peer-file'), card => ({
    card,
    editor: card.querySelector('textarea'),
    revision: card.querySelector('[data-revision]'),
    compositionStart: null,
    deferredArrival: undefined,
  }));
  const filename = files[0].card.querySelector('label').textContent;
  const pending = new Map();
  let syncedText = files[0].editor.value;
  let revision = 1;
  let transferring = false;
  let flight;

  speed.querySelector('strong').textContent = editBenchmark.textContent;
  speed.hidden = false;

  function animateMascot(forward) {
    flight?.cancel();
    if (reducedMotion.matches || workspace.hidden) return;

    const vertical = getComputedStyle(link).getPropertyValue('--peer-axis').trim() === 'vertical';
    const span = vertical ? link.clientHeight : link.clientWidth;
    const distance = span / 2 * (forward ? 1 : -1);
    const axis = vertical ? 'Y' : 'X';
    const facing = !vertical && !forward ? ' scaleX(-1)' : '';
    const start = 'translate' + axis + '(' + -distance + 'px)' + facing;
    const end = 'translate' + axis + '(' + distance + 'px)' + facing;
    const duration = syncDelay + 170;
    flight = mascot.animate([
      { transform: start, opacity: 1 },
      { transform: end, opacity: 1, offset: syncDelay / duration },
      { transform: end, opacity: 0 },
    ], { duration });
  }

  function transferNext() {
    if (transferring) return;
    for (const [source, text] of pending) {
      if (text === syncedText) {
        pending.delete(source);
        source.card.classList.remove('has-pending-edit');
        continue;
      }

      transferring = true;
      // Recheck a newly empty file, as Workspace::confirm_newly_empty does.
      if (text === '') setTimeout(() => sendSnapshot(source), truncationGrace);
      else sendSnapshot(source);
      return;
    }
    if (revision > 1 && files.every(file => file.editor.value === syncedText)) {
      status.textContent = filename + ' is at revision ' + revision + ' on both machines.';
    }
  }

  function sendSnapshot(source) {
    const text = pending.get(source);
    pending.delete(source);
    source.card.classList.remove('has-pending-edit');
    if (text === syncedText) {
      transferring = false;
      transferNext();
      return;
    }

    const forward = source === files[0];
    const destination = files[forward ? 1 : 0];
    revision += 1;
    const mark = 'r' + String(revision).padStart(2, '0');
    for (const file of files) file.card.classList.remove('is-synced');
    source.revision.textContent = mark;

    setTimeout(() => {
      if (!pending.has(destination)) {
        if (destination.compositionStart === null) destination.editor.value = text;
        else destination.deferredArrival = text;
      }
      syncedText = text;
      destination.revision.textContent = mark;
      destination.card.classList.add('is-synced');
      transferring = false;
      transferNext();
    }, syncDelay);
    animateMascot(forward);
  }

  function recordWrite(file) {
    // Model the watcher by keeping the latest write per peer while a round runs.
    pending.delete(file);
    pending.set(file, file.editor.value);
    file.card.classList.add('has-pending-edit');
    queueMicrotask(transferNext);
  }

  for (const file of files) {
    const { editor } = file;
    editor.readOnly = false;
    editor.addEventListener('input', event => {
      if (!event.isComposing && file.compositionStart === null) recordWrite(file);
    });
    editor.addEventListener('compositionstart', () => {
      file.compositionStart = editor.value;
    });
    editor.addEventListener('compositionend', () => {
      const changed = editor.value !== file.compositionStart;
      file.compositionStart = null;
      if (changed) recordWrite(file);
      else if (file.deferredArrival !== undefined) editor.value = file.deferredArrival;
      file.deferredArrival = undefined;
    });
  }
}

for (const workspace of workspaces) initializeWorkspace(workspace);
showWorkspace(workspaceSwitch.querySelector(':checked').value);
workspaceSwitch.hidden = false;
workspaceSwitch.addEventListener('change', event => showWorkspace(event.target.value));
