const navToggle = document.querySelector('#nav-menu-toggle');
const navMenu = document.querySelector('#nav-menu');
const nav = navToggle.closest('nav');
navToggle.hidden = false;

navToggle.addEventListener('click', () => {
  navToggle.setAttribute('aria-expanded', navToggle.getAttribute('aria-expanded') === 'false');
});
nav.addEventListener('focusout', event => {
  if (event.relatedTarget && !nav.contains(event.relatedTarget)) {
    navToggle.setAttribute('aria-expanded', 'false');
  }
});
document.addEventListener('click', event => {
  if (!navToggle.contains(event.target) && (!navMenu.contains(event.target) || event.target.closest('a'))) {
    navToggle.setAttribute('aria-expanded', 'false');
  }
});
document.addEventListener('keydown', event => {
  if (event.key === 'Escape' && navToggle.getAttribute('aria-expanded') === 'true') {
    navToggle.setAttribute('aria-expanded', 'false');
    navToggle.focus();
  }
});

const board = document.querySelector('#sync-board');
const configToggle = document.querySelector('#config-toggle');
const configPanel = document.querySelector('#peer-security');
configToggle.hidden = false;

function showConfig(open) {
  configToggle.setAttribute('aria-expanded', String(open));
  board.hidden = open;
  configPanel.hidden = !open;
  configToggle.focus({ preventScroll: true });
}

configToggle.addEventListener('click', () => showConfig(configPanel.hidden));
configToggle.closest('.demo-stage').addEventListener('keydown', event => {
  if (event.key === 'Escape' && !configPanel.hidden) showConfig(false);
});

const editors = [...board.querySelectorAll('textarea')];
const statusLine = document.querySelector('#sync-status');
const motion = matchMedia('(prefers-reduced-motion: reduce)');
// The original demo crossed the peer link in 75 ms, then faded on arrival.
const travelMs = 75;
const fadeMs = 170;

function animateTransfer(source, destination) {
  if (motion.matches) return;
  const outbound = source.closest('.laptop') !== null;
  const peer = outbound ? destination : source;
  const track = peer.closest('.machine').querySelector('.sync-track');
  const carrier = track.firstElementChild;
  const vertical = getComputedStyle(track).getPropertyValue('--axis').trim() === 'vertical';
  const forward = vertical && peer.closest('.devbox') ? !outbound : outbound;
  const axis = vertical ? 'Y' : 'X';
  const distance = (vertical ? track.clientHeight : track.clientWidth) / 2;
  const facing = vertical ? ' rotate(' + (forward ? 90 : -90) + 'deg)' : (forward ? '' : ' scaleX(-1)');
  const at = offset => 'translate' + axis + '(' + offset + 'px)' + facing;
  const start = at(forward ? -distance : distance);
  const end = at(forward ? distance : -distance);
  for (const flight of carrier.getAnimations()) flight.cancel();
  carrier.animate([
    { transform: start, opacity: 1 },
    { transform: end, opacity: 1, offset: travelMs / (travelMs + fadeMs) },
    { transform: end, opacity: 0 },
  ], { duration: travelMs + fadeMs });
}

function sync(source, destination) {
  if (destination.value === source.value) return;
  destination.value = source.value;
  const filename = source.labels[0].textContent;
  const machine = destination.closest('.machine').querySelector('h3').textContent;
  statusLine.textContent = filename + ' synced to ' + machine + '.';
  animateTransfer(source, destination);
}

for (const editor of editors) {
  const peer = editors.find(other => other !== editor && other.dataset.route === editor.dataset.route);
  editor.readOnly = false;
  editor.addEventListener('input', event => {
    if (!event.isComposing) sync(editor, peer);
  });
  editor.addEventListener('compositionend', () => sync(editor, peer));
}

// Keep Fileroach and the selected peer visible on narrow screens.
const comparison = document.querySelector('#comparison');
const picker = document.querySelector('.compare-picker');
const selectTool = picker.querySelector('select');
const compact = matchMedia('(max-width: 52rem)');
for (const header of [...comparison.tHead.rows[0].cells].slice(2)) {
  selectTool.add(new Option(header.textContent, header.cellIndex));
}

function showTools() {
  picker.hidden = !compact.matches;
  for (const row of comparison.rows) {
    for (const cell of [...row.cells].slice(2)) {
      cell.hidden = compact.matches && cell.cellIndex !== Number(selectTool.value);
    }
  }
}
selectTool.addEventListener('change', showTools);
compact.addEventListener('change', showTools);
showTools();
