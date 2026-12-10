const copyStatus = document.querySelector('#copy-status');

if (navigator.clipboard) {
  for (const button of document.querySelectorAll('[data-copy]')) {
    const label = button.getAttribute('aria-label');
    const caption = button.textContent;
    let reset;
    button.hidden = false;
    button.addEventListener('click', async () => {
      clearTimeout(reset);
      try {
        const example = document.getElementById(button.dataset.copy);
        await navigator.clipboard.writeText(example.textContent);
        const feedback = label.replace('Copy', 'Copied');
        button.textContent = 'Copied';
        button.setAttribute('aria-label', feedback);
        copyStatus.textContent = feedback;
      } catch {
        button.textContent = 'Retry';
        button.setAttribute('aria-label', 'Retry: ' + label);
        copyStatus.textContent = 'Clipboard unavailable. Select the text to copy it.';
      }
      reset = setTimeout(() => {
        button.textContent = caption;
        button.setAttribute('aria-label', label);
      }, 2200);
    });
  }
}

const pair = document.querySelector('#peer-pair');
const pairStatus = document.querySelector('#pair-status');
const direction = pair.querySelector('.peer-direction');
const speed = pair.querySelector('#peer-speed');
const link = pair.querySelector('.peer-link');
const mascot = link.querySelector('.peer-mascot');
const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)');
const editBenchmark = document.querySelector('#single-edit-p95');
const syncDelay = Number(editBenchmark.dataset.milliseconds);
const truncationGrace = 30;
const files = Array.from(pair.querySelectorAll('[data-peer-file]'), card => ({
  card,
  editor: card.querySelector('textarea'),
  revision: card.querySelector('[data-revision]'),
  compositionStart: null,
  deferredArrival: undefined,
}));
const pending = new Map();
let syncedText = files[0].editor.value;
let revision = 1;
let transferring = false;
let flight;

speed.textContent = editBenchmark.textContent;
speed.parentElement.hidden = false;

function animateMascot(forward) {
  flight?.cancel();
  if (reducedMotion.matches) return;

  const vertical = getComputedStyle(link).getPropertyValue('--peer-axis').trim() === 'vertical';
  const span = vertical ? link.clientHeight : link.clientWidth;
  const distance = span / 2 * (forward ? 1 : -1);
  const axis = vertical ? 'Y' : 'X';
  const rotation = vertical ? ' rotate(' + (forward ? 90 : -90) + 'deg)' : ' scaleX(' + (forward ? 1 : -1) + ')';
  const start = 'translate' + axis + '(' + -distance + 'px)' + rotation;
  const end = 'translate' + axis + '(' + distance + 'px)' + rotation;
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
    pairStatus.textContent = 'Both machines have revision ' + revision + '.';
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

  const destination = files.find(file => file !== source);
  revision += 1;
  const mark = 'r' + String(revision).padStart(2, '0');
  const forward = source.card.dataset.peerFile === 'laptop';
  for (const file of files) file.card.classList.remove('is-synced');
  source.revision.textContent = mark;
  direction.textContent = forward ? '→' : '←';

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

const configs = pair.querySelectorAll('details.terminal');
for (const config of configs) {
  const summary = config.querySelector('summary');
  summary.addEventListener('click', event => {
    event.preventDefault();
    const open = !config.open;
    for (const peerConfig of configs) peerConfig.open = open;
    summary.scrollIntoView({ block: 'nearest', behavior: 'instant' });
  });
}
