// Draws the stacked monthly chart from the JSON the server put into the page.
const data = JSON.parse(document.getElementById('chart-data').textContent);
new Chart(document.getElementById('chart'), {
  type: 'bar',
  data: {
    labels: data.months,
    datasets: data.groups.map(g => ({ label: g.name, data: g.values })),
  },
  options: {
    maintainAspectRatio: false,
    scales: { x: { stacked: true }, y: { stacked: true, title: { display: true, text: '€' } } },
  },
});
