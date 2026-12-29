// 奥から手前へ断面を重ね、点の密度で地形の陰影を表す。
const ctx = document.querySelector("#terrain").getContext("2d");
ctx.canvas.hidden = false;
ctx.scale(2, 2);
const ink = "#252520";
const orange = "#f05422";
const paper = "#faf9f5";

function dot(x, y, r, color) {
  ctx.beginPath();
  ctx.arc(x, y, r, 0, 2 * Math.PI);
  ctx.fillStyle = color;
  ctx.fill();
}

function peak(x, center, width) {
  return Math.exp(-(((x - center) / width) ** 2));
}

function ridge(x, z) {
  const t = x + z * 0.5;
  return 300 + z * 0.86
    - 169 * peak(t, 404, 96) * peak(z, 28, 78)
    - 119 * peak(t, 748, 160) * peak(z, 104, 95)
    - 83 * peak(t, 365, 154) * peak(z, 146, 64)
    - 71 * peak(t, 860, 183) * peak(z, 227, 64)
    + 16 * Math.sin(t / 44 + z / 55)
    + 10 * Math.cos(t / 24 - z / 54)
    + 5 * Math.sin(t / 13 + z / 34)
    + 2 * Math.cos(t / 6 - z / 11);
}

dot(548, 154, 92, orange);
for (let z = 0; z <= 260; z += 2) {
  ctx.beginPath();
  ctx.moveTo(0, 560);
  for (let x = 0; x <= 780; x += 2) ctx.lineTo(x, ridge(x, z));
  ctx.lineTo(780, 560);
  ctx.fillStyle = paper;
  ctx.fill();
  for (let x = (z % 4) * 0.7; x < 780; x += 2.8) {
    const y = ridge(x, z);
    const slope = (ridge(x + 2, z) - y) / 2;
    const radius = 0.77 + 0.44 * Math.tanh(slope * 1.6);
    dot(x, y, radius, ink);
  }
}

// 用紙の端と本文の近くで点群をフェードさせる。
for (const [x, y, endX, endY] of [[0, 0, 205, 0], [780, 0, 685, 0], [0, 535, 0, 405]]) {
  const fade = ctx.createLinearGradient(x, y, endX, endY);
  fade.addColorStop(0, paper);
  fade.addColorStop(1, paper + "00");
  ctx.fillStyle = fade;
  ctx.fillRect(0, 0, 780, 550);
}

ctx.strokeStyle = "#93938a";
for (const x of [150, 694]) {
  for (const y of [78, 469]) {
    ctx.beginPath();
    ctx.moveTo(x - 5, y);
    ctx.lineTo(x + 5, y);
    ctx.moveTo(x, y - 5);
    ctx.lineTo(x, y + 5);
    ctx.stroke();
  }
}

for (const [x, z, height] of [[217, 130, 102], [408, 28, 98], [610, 178, 112]]) {
  const y = ridge(x, z);
  ctx.strokeStyle = orange;
  ctx.beginPath();
  ctx.moveTo(x, y);
  ctx.lineTo(x, y - height);
  ctx.stroke();
  dot(x, y, 4, orange);
  dot(x, y - height, 10, orange + "33");
  dot(x, y - height, 5, orange);
}
