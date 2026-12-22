// Zooms the receipt photo in at the clicked spot, and out again. Without this script, or with
// Ctrl held, the click opens the photo itself.
const photo = document.querySelector('.photo');
photo.querySelector('a').addEventListener('click', event => {
  if (event.ctrlKey || event.metaKey || event.shiftKey) return;
  event.preventDefault();
  const image = photo.querySelector('img');
  const panel = photo.getBoundingClientRect();
  const before = image.getBoundingClientRect();
  // The keyboard has no spot to zoom to, so it takes the middle.
  const fromKeyboard = event.detail === 0;
  const x = fromKeyboard ? panel.left + panel.width / 2 : event.clientX;
  const y = fromKeyboard ? panel.top + panel.height / 2 : event.clientY;
  photo.classList.toggle('zoomed');
  const scale = image.getBoundingClientRect().width / before.width;
  photo.scrollLeft = (x - before.left) * scale - (x - panel.left);
  photo.scrollTop = (y - before.top) * scale - (y - panel.top);
});
