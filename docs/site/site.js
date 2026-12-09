const metrics = {
  seed: {
    title: '20,000-file seed',
    unit: 's',
    figures: { fileroach: [1.392], rsync: [1.162], syncthing: [49.624], mutagen: [4.002], tomo: [1.629] },
    decimals: 3,
    note: 'Dec 8 · 195 MiB, two empty tmpfs targets per tool. Timed until files were visible on the peer.',
  },
  edit: {
    title: 'Single edit',
    unit: 'ms',
    figures: { fileroach: [23.6, 28.6], rsync: [], syncthing: [1417.2, 1429], mutagen: [68.3, 86.3], tomo: [18.2, 25.6] },
    decimals: 1,
    note: 'Dec 7 · 100 individual 4 KiB appends. Timed until visible on the peer. rsync ran as an on-demand copy.',
  },
  burst: {
    title: '100-edit burst',
    unit: 'ms',
    figures: { fileroach: [44.1, 88.6], rsync: [], syncthing: [1544.8, 1569], mutagen: [93.5, 122.2], tomo: [21.9, 86.0] },
    decimals: 1,
    note: 'Dec 7 · 25 bursts of 100 appends. Timed until visible on the peer. rsync ran as an on-demand copy.',
  },
};

const chartTitle = document.querySelector('#chart-title');
const chartNote = document.querySelector('#chart-note');
const durableResult = document.querySelector('#durable-result');
const rows = document.querySelectorAll('#chart-rows tr');
const tailCells = document.querySelectorAll('[data-tail]');
const controls = document.querySelector('.chart-controls');
const buttons = [...controls.querySelectorAll('button')];

for (const button of buttons) {
  button.addEventListener('click', () => {
    const selected = button.dataset.metric;
    const metric = metrics[selected];
    const maximum = Math.max(...Object.values(metric.figures).map(([median = 0]) => median));
    const format = new Intl.NumberFormat('en-US', {
      minimumFractionDigits: metric.decimals,
      maximumFractionDigits: metric.decimals,
    });
    const formatTime = (value) => `${format.format(value)} ${metric.unit}`;

    chartTitle.textContent = metric.title;
    chartNote.textContent = metric.note;
    durableResult.hidden = selected !== 'seed';
    tailCells.forEach((cell) => { cell.hidden = selected === 'seed'; });
    buttons.forEach((control) => control.setAttribute('aria-pressed', control === button));

    rows.forEach((row) => {
      const [median, tail] = metric.figures[row.dataset.tool];
      const ratio = 100 * (median ?? 0) / maximum;
      row.querySelector('.track span').style.setProperty('--ratio', `${ratio}%`);
      const medianCell = row.querySelector('.median');
      medianCell.textContent = median === undefined ? 'One-shot' : formatTime(median);
      medianCell.classList.toggle('one-shot', median === undefined);
      row.querySelector('.tail').textContent = tail === undefined ? '—' : formatTime(tail);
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
