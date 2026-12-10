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
const editBenchmark = document.querySelector('#single-edit-p95');
const syncDelay = Number(editBenchmark.dataset.milliseconds);
const editButtons = pair.querySelectorAll('[data-edit]');
const files = {
  laptop: pair.querySelector('[data-peer-file="laptop"]'),
  devbox: pair.querySelector('[data-peer-file="devbox"]'),
};
const fileStates = ['draft', 'queued', 'running', 'passed'];
let revision = 1;
let transferring = false;

speed.textContent = editBenchmark.textContent;
speed.parentElement.hidden = false;
pair.style.setProperty('--peer-sync-delay', syncDelay + 'ms');

function showRevision(file, mark, content) {
  file.querySelector('[data-revision]').textContent = mark;
  file.querySelector('[data-file-content]').textContent = content;
}

for (const button of editButtons) {
  button.hidden = false;
  button.addEventListener('click', () => {
    if (transferring) return;
    transferring = true;

    const source = button.dataset.edit;
    const destination = source === 'laptop' ? 'devbox' : 'laptop';
    revision += 1;
    const mark = 'r' + String(revision).padStart(2, '0');
    const content = 'status: ' + fileStates[(revision - 1) % fileStates.length];
    files[destination].classList.remove('is-synced');
    files[source].classList.remove('is-synced');
    files[source].classList.add('is-editing');
    showRevision(files[source], mark, content);
    pair.dataset.direction = source;
    direction.textContent = source === 'laptop' ? '→' : '←';
    for (const edit of editButtons) edit.setAttribute('aria-disabled', 'true');

    setTimeout(() => {
      showRevision(files[destination], mark, content);
      files[source].classList.remove('is-editing');
      files[destination].classList.add('is-synced');
      delete pair.dataset.direction;
      pairStatus.textContent = 'Both machines have revision ' + revision + '.';
      for (const edit of editButtons) edit.removeAttribute('aria-disabled');
      transferring = false;
    }, syncDelay);
  });
}

const configSwitch = document.querySelector('.peer-config-switch');
const configButtons = configSwitch.querySelectorAll('[data-config-select]');
const configPanels = document.querySelectorAll('[data-config-panel]');

for (const panel of configPanels) panel.hidden = panel.dataset.configPanel !== 'laptop';
configSwitch.hidden = false;
for (const button of configButtons) {
  button.addEventListener('click', () => {
    for (const option of configButtons) option.setAttribute('aria-pressed', String(option === button));
    for (const panel of configPanels) panel.hidden = panel.dataset.configPanel !== button.dataset.configSelect;
  });
}
