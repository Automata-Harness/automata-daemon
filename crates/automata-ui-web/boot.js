import init from '/app.js';
init().catch((error) => {
  const root = document.getElementById('app');
  if (root) root.textContent = 'Automata failed to load: ' + error;
  console.error(error);
});
