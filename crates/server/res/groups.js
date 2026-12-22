// Saves a group's type as soon as it is chosen, without losing the place on the page.
let saving = Promise.resolve();
for (const form of document.querySelectorAll('.type')) {
  const status = form.querySelector('[role=status]');
  form.addEventListener('change', () => {
    const body = new URLSearchParams(new FormData(form));
    status.textContent = 'Saving…';
    // One after the other, so the last choice wins.
    saving = saving.then(async () => {
      const saved = await fetch(form.action, { method: 'POST', body }).then(r => r.ok, () => false);
      status.textContent = saved ? 'Saved' : 'Not saved. Reload the page and try again.';
      status.className = saved ? 'message' : 'error';
    });
  });
}
