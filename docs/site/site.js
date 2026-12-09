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
      copyStatus.textContent = 'Command copied to the clipboard.';
    } catch {
      copyButton.textContent = 'Try again';
      copyStatus.textContent = 'Clipboard unavailable. Select and copy the command.';
    }
    reset = setTimeout(() => { copyButton.textContent = 'Copy'; }, 2200);
  });
}
