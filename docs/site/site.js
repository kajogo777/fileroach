const workloads = {
  seed: {
    columns: ['Arrival p95'],
    rows: [
      ['Fileroach', '1.471 s'],
      ['rsync', '1.192 s'],
      ['Syncthing', '49.655 s'],
      ['Mutagen', '4.460 s'],
      ['Tomo', '1.689 s'],
    ],
    note: '195 MiB to empty targets. Fileroach durable-ready p95 was 1.687 s.',
  },
  edit: {
    columns: ['Arrival p95'],
    rows: [
      ['Fileroach', '28.6 ms'],
      ['rsync', 'One-shot'],
      ['Syncthing', '1,429.0 ms'],
      ['Mutagen', '86.3 ms'],
      ['Tomo', '25.6 ms'],
    ],
    note: '100 individual saves. rsync ran on demand.',
  },
  burst: {
    columns: ['Arrival p95'],
    rows: [
      ['Fileroach', '88.6 ms'],
      ['rsync', 'One-shot'],
      ['Syncthing', '1,569.0 ms'],
      ['Mutagen', '122.2 ms'],
      ['Tomo', '86.0 ms'],
    ],
    note: '25 bursts of 100 edits. rsync ran on demand.',
  },
  model: {
    columns: ['Upload p95', 'Edit p95'],
    rows: [
      ['Fileroach', '4.14 s', '268 ms'],
      ['rsync', '2.73 s', 'One-shot'],
      ['Tomo', '4.90 s', '1,102 ms'],
    ],
    note: '420 MiB model upload with eight Python saves per run.',
  },
  kernel: {
    columns: ['Seed p95', 'Switch + tests p95'],
    rows: [
      ['Fileroach', '178.35 s', '47.34 s'],
      ['rsync', '24.39 s', '18.44 s'],
    ],
    note: '1.38 GiB checkout. Switch branches and run two kernel self-tests.',
  },
};

const picker = document.querySelector('.workload-picker');
const select = document.querySelector('#benchmark-workload');
const table = document.querySelector('.benchmark-results');
const note = document.querySelector('#benchmark-note');

select.addEventListener('change', () => {
  const workload = workloads[select.value];
  table.setAttribute('aria-label', select.selectedOptions[0].textContent);
  const headings = [...table.tHead.rows[0].cells].slice(1);
  headings.forEach((heading, index) => {
    heading.textContent = workload.columns[index] ?? '';
    heading.hidden = index >= workload.columns.length;
  });

  const rows = workload.rows.map(([tool, ...times]) => {
    const row = document.createElement('tr');
    row.classList.toggle('own', tool === 'Fileroach');
    const name = document.createElement('th');
    name.scope = 'row';
    name.textContent = tool;
    row.append(name);

    for (const time of times) {
      const cell = row.insertCell();
      cell.textContent = time;
      cell.classList.toggle('one-shot', time === 'One-shot');
    }
    return row;
  });
  table.tBodies[0].replaceChildren(...rows);
  note.textContent = workload.note;
});
picker.hidden = false;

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
