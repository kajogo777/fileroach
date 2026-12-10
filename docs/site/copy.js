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
