const copyStatus = document.querySelector('#copy-status');

if (navigator.clipboard) {
  for (const button of document.querySelectorAll('[data-copy]')) {
    const label = button.getAttribute('aria-label');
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
        button.textContent = 'Copy';
        button.setAttribute('aria-label', label);
      }, 2200);
    });
  }
}

const pair = document.querySelector('#peer-pair');
const pairStatus = document.querySelector('#pair-status');
const direction = pair.querySelector('.peer-direction');
const speed = pair.querySelector('#peer-speed');
const speedNote = document.querySelector('#peer-speed-note');
const editBenchmark = document.querySelector('#single-edit-p95');
const syncDelay = Number(editBenchmark.dataset.milliseconds);
const editButtons = pair.querySelectorAll('[data-edit]');
const files = {
  laptop: pair.querySelector('[data-peer-file="laptop"]'),
  buildbox: pair.querySelector('[data-peer-file="buildbox"]'),
};
const names = { laptop: 'Laptop', buildbox: 'Build box' };
let revision = 1;
let transferring = false;

pairStatus.hidden = false;
for (const file of Object.values(files)) file.hidden = false;
for (const button of editButtons) {
  button.addEventListener('click', () => {
    if (transferring) return;
    transferring = true;

    const source = button.dataset.edit;
    const destination = source === 'laptop' ? 'buildbox' : 'laptop';
    const nextRevision = 'Revision ' + ++revision;
    files[destination].classList.remove('is-synced');
    files[source].classList.remove('is-synced');
    files[source].classList.add('is-editing');
    files[source].querySelector('[data-revision]').textContent = nextRevision;
    pair.dataset.direction = source;
    direction.textContent = source === 'laptop' ? '→' : '←';
    speed.textContent = editBenchmark.textContent;
    speed.hidden = false;
    speedNote.hidden = false;
    pairStatus.textContent = names[source] + ' → ' + names[destination] + ' · Syncing notes.txt';
    for (const edit of editButtons) edit.setAttribute('aria-disabled', 'true');

    setTimeout(() => {
      files[destination].querySelector('[data-revision]').textContent = nextRevision;
      files[source].classList.remove('is-editing');
      files[destination].classList.add('is-synced');
      delete pair.dataset.direction;
      pairStatus.textContent = names[destination] + ' received revision ' + revision + '.';
      for (const edit of editButtons) edit.removeAttribute('aria-disabled');
      transferring = false;
    }, syncDelay);
  });
}
