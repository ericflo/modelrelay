// Send a little chat traffic through the stack's relay, so the dashboard's
// routing figures are not all zeros.
//   node traffic.js [seconds]   seconds of slow streams afterwards, to show busy slots
const fs = require('fs');
const path = require('path');
const { RUN, RELAY } = require('./lib');
const key = fs.readFileSync(path.join(RUN, 'api_key'), 'utf8').trim();
const base = RELAY;
const sys = 'You are a careful coding assistant. '.repeat(40);

async function chat(model, turns, stream, delay) {
  const messages = [{ role: 'system', content: sys + model }];
  for (let t = 0; t < turns; t++) {
    messages.push({ role: 'user', content: 'Question ' + t + ': explain routing step ' + t + ' in one line.' });
    const r = await fetch(base + '/v1/chat/completions', {
      method: 'POST', headers: { Authorization: 'Bearer ' + key, 'Content-Type': 'application/json' },
      body: JSON.stringify({ model, messages, stream, x_delay: delay }),
    });
    const text = await r.text();
    if (!r.ok) console.error(model, r.status, text.slice(0, 120));
    messages.push({ role: 'assistant', content: 'Answer ' + t });
  }
}

(async () => {
  const hold = Number(process.argv[2] || 0);
  const jobs = [];
  for (let i = 0; i < 4; i++) jobs.push(chat('qwen3-coder-30b', 4, i % 2 === 0, 0.02));
  for (let i = 0; i < 3; i++) jobs.push(chat('llama3.3:70b', 3, true, 0.02));
  jobs.push(chat('gemma-3-27b', 2, false, 0.05));
  await Promise.all(jobs);
  if (hold > 0) {
    const slow = [];
    const per = hold / 18;
    for (let i = 0; i < 5; i++) slow.push(chat('qwen3-coder-30b', 1, true, per));
    for (let i = 0; i < 4; i++) slow.push(chat('llama3.3:70b', 1, true, per));
    await Promise.all(slow);
  }
  console.log('traffic done');
})().catch((e) => { console.error(e); process.exit(1); });
