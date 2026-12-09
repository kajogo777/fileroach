const metrics = {
  seed: {
    title: '20,000-file seed',
    measure: 'p50 · seconds',
    unit: 's',
    figures: [1.471, 1.719, 1.273],
    decimals: 3,
    note: '195 MiB per run. Five empty tmpfs targets per tool. Measures peer visibility.',
  },
  edit: {
    title: 'Single edit',
    measure: 'p95 · milliseconds',
    unit: 'ms',
    figures: [25.9, 25.2, null],
    decimals: 1,
    note: '100 individual 4 KiB appends. Measures peer visibility. rsync was measured for seeding only.',
  },
  burst: {
    title: '100-edit burst',
    measure: 'p95 · milliseconds',
    unit: 'ms',
    figures: [96.2, 62.4, null],
    decimals: 1,
    note: '25 bursts of 100 appends. Measures peer visibility. rsync was measured for seeding only.',
  },
};

const chartTitle = document.querySelector('#chart-title');
const chartNote = document.querySelector('#chart-note');
const rows = document.querySelectorAll('#chart-rows li');
const controls = document.querySelector('.chart-controls');
const buttons = [...controls.querySelectorAll('button')];

for (const button of buttons) {
  button.addEventListener('click', () => {
    const metric = metrics[button.dataset.metric];
    const maximum = Math.max(...metric.figures);
    const measure = document.createElement('span');
    measure.textContent = metric.measure;

    chartTitle.replaceChildren(metric.title, measure);
    chartNote.textContent = metric.note;
    buttons.forEach((control) => control.setAttribute('aria-pressed', control === button));

    rows.forEach((row, index) => {
      const figure = metric.figures[index];
      row.querySelector('.track span').style.setProperty('--ratio', `${100 * figure / maximum}%`);
      row.querySelector('.result').textContent = figure === null
        ? '—'
        : `${figure.toFixed(metric.decimals)} ${metric.unit}`;
    });
  });
}
controls.hidden = false;

const copyButton = document.querySelector('.copy-button');
const copyStatus = document.querySelector('#copy-status');
if (navigator.clipboard) {
  let reset;
  copyButton.hidden = false;
  copyButton.addEventListener('click', async () => {
    clearTimeout(reset);
    try {
      const example = document.getElementById(copyButton.dataset.copy);
      await navigator.clipboard.writeText(example.textContent);
      copyButton.textContent = 'Copied';
      copyStatus.textContent = 'Configuration copied to the clipboard.';
    } catch {
      copyButton.textContent = 'Try again';
      copyStatus.textContent = 'Clipboard unavailable. Select and copy the configuration.';
    }
    reset = setTimeout(() => { copyButton.textContent = 'Copy'; }, 2200);
  });
}
