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
const files = Array.from(pair.querySelectorAll('[data-peer-file]'), form => ({
  form,
  editor: form.querySelector('textarea'),
  revision: form.querySelector('[data-revision]'),
  save: form.querySelector('.save-button'),
}));
let savedText = files[0].editor.value;
let revision = 1;
let transferring = false;
let flight;

speed.textContent = editBenchmark.textContent;
speed.parentElement.hidden = false;

function updateEditors() {
  for (const { form, editor, save } of files) {
    const dirty = editor.value !== savedText;
    form.classList.toggle('has-draft', dirty);
    save.disabled = transferring || !dirty;
  }
}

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

for (const source of files) {
  const destination = files.find(file => file !== source);
  source.editor.readOnly = false;
  source.save.hidden = false;
  source.editor.addEventListener('input', updateEditors);
  source.form.addEventListener('submit', event => {
    event.preventDefault();
    const content = source.editor.value;
    if (transferring || content === savedText) return;

    transferring = true;
    revision += 1;
    const mark = 'r' + String(revision).padStart(2, '0');
    const forward = source.form.dataset.peerFile === 'laptop';
    for (const file of files) file.form.classList.remove('is-synced');
    source.revision.textContent = mark;
    direction.textContent = forward ? '→' : '←';
    updateEditors();

    setTimeout(() => {
      // Preserve a draft the visitor is still editing on the receiving machine.
      if (destination.editor.value === savedText) destination.editor.value = content;
      savedText = content;
      destination.revision.textContent = mark;
      destination.form.classList.add('is-synced');
      pairStatus.textContent = 'Both machines have revision ' + revision + '.';
      transferring = false;
      updateEditors();
    }, syncDelay);
    animateMascot(forward);
  });
}
updateEditors();
