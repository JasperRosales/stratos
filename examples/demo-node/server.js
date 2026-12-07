const http = require('http');

const port = process.env.PORT || 3000;
const name = process.env.APP_NAME || 'demo-node';
let started = Date.now();

const server = http.createServer((req, res) => {
  if (req.url === '/health') {
    res.writeHead(200, { 'Content-Type': 'text/plain' });
    res.end('ok\n');
    return;
  }
  res.writeHead(200, { 'Content-Type': 'text/html' });
  res.end(
    `<h1>${name}</h1><p>listening on port ${port} (pid ${process.pid})</p>` +
      `<p>uptime: ${Math.round((Date.now() - started) / 1000)}s</p>`,
  );
});

server.listen(port, () => {
  console.log(`${name} listening on port ${port}`);
  setInterval(() => console.log(`heartbeat from ${name} on :${port}`), 30000).unref();
});
