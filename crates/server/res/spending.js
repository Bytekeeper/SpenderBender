// Draws the stacked monthly chart from the JSON the server put into the page.
const data = JSON.parse(document.getElementById('chart-data').textContent);
let chart;
function draw() {
  const style = getComputedStyle(document.documentElement);
  const color = name => style.getPropertyValue(name).trim();
  // Neighbours in this order stay distinct for colour-blind readers too. The ninth is "other".
  const series = color('--series').split(/\s+/);
  Chart.defaults.color = color('--muted');
  Chart.defaults.borderColor = color('--line');
  chart?.destroy();
  chart = new Chart(document.getElementById('chart'), {
    type: 'bar',
    data: {
      labels: data.months,
      datasets: data.groups.map((g, i) => ({
        label: g.name,
        data: g.values,
        backgroundColor: series[i],
        borderColor: color('--panel'),
        borderWidth: { top: 1 },
      })),
    },
    options: {
      animation: false,
      maintainAspectRatio: false,
      scales: { x: { stacked: true }, y: { stacked: true, title: { display: true, text: '€' } } },
    },
  });
}
draw();
matchMedia('(prefers-color-scheme: dark)').addEventListener('change', draw);
