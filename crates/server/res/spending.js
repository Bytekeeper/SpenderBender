// Draws the stacked monthly chart from the JSON the server put into the page.
// Neighbours in this order stay distinct for colour-blind readers too. The ninth is "other".
const colors = ['#257de0', '#f47230', '#00b894', '#f2a600', '#ee7fac', '#008a17', '#6a4ce2', '#ec4647', '#a3a3a3'];
const data = JSON.parse(document.getElementById('chart-data').textContent);
new Chart(document.getElementById('chart'), {
  type: 'bar',
  data: {
    labels: data.months,
    datasets: data.groups.map((g, i) => ({
      label: g.name,
      data: g.values,
      backgroundColor: colors[i],
      borderColor: '#fff',
      borderWidth: { top: 1 },
    })),
  },
  options: {
    maintainAspectRatio: false,
    scales: { x: { stacked: true }, y: { stacked: true, title: { display: true, text: '€' } } },
  },
});
