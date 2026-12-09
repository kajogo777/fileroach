const metrics = {
  seed: {
    title: '20,000-file seed',
    measure: 'p50 · seconds',
    unit: 's',
    figures: { fileroach: 1.392, rsync: 1.162, syncthing: 49.624, mutagen: 4.002, tomo: 1.629 },
    decimals: 3,
    note: 'Dec 8 · 195 MiB, two empty tmpfs targets per tool. Timed until files were visible on the peer.',
  },
  edit: {
    title: 'Single edit',
    measure: 'p95 · milliseconds',
    unit: 'ms',
    figures: { fileroach: 28.6, rsync: null, syncthing: 1429.0, mutagen: 86.3, tomo: 25.6 },
    decimals: 1,
    note: 'Dec 7 · 100 individual 4 KiB appends. Timed until visible on the peer. rsync was measured for seeding only.',
  },
  burst: {
    title: '100-edit burst',
    measure: 'p50 · milliseconds',
    unit: 'ms',
    figures: { fileroach: 44.1, rsync: null, syncthing: 1544.8, mutagen: 93.5, tomo: 21.9 },
    decimals: 1,
    note: 'Dec 7 · 25 bursts of 100 appends. Timed until visible on the peer. rsync was measured for seeding only.',
  },
};

const chartTitle = document.querySelector('#chart-title');
const chartNote = document.querySelector('#chart-note');
const durableResult = document.querySelector('#durable-result');
const rows = document.querySelectorAll('#chart-rows li');
const controls = document.querySelector('.chart-controls');
const buttons = [...controls.querySelectorAll('button')];

for (const button of buttons) {
  button.addEventListener('click', () => {
    const selected = button.dataset.metric;
    const metric = metrics[selected];
    const maximum = Math.max(...Object.values(metric.figures));
    const format = new Intl.NumberFormat('en-US', {
      minimumFractionDigits: metric.decimals,
      maximumFractionDigits: metric.decimals,
    });
    const measure = document.createElement('span');
    measure.textContent = metric.measure;

    chartTitle.replaceChildren(metric.title, measure);
    chartNote.textContent = metric.note;
    durableResult.hidden = selected !== 'seed';
    buttons.forEach((control) => control.setAttribute('aria-pressed', control === button));

    rows.forEach((row) => {
      const figure = metric.figures[row.dataset.tool];
      const ratio = figure === null ? 0 : 100 * figure / maximum;
      row.querySelector('.track span').style.setProperty('--ratio', `${ratio}%`);
      const result = row.querySelector('.result');
      result.textContent = figure === null ? 'N/A' : `${format.format(figure)} ${metric.unit}`;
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
