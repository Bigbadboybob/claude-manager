// Diagnostic fixture only: no Python or live CM socket. Match agy's protocol.
const fs = require('node:fs'), readline = require('node:readline');
const log = process.env.AGY_SMOKE_EVIDENCE + '/mcp-launcher.log';
readline.createInterface({input:process.stdin}).on('line', line => {
  const request = JSON.parse(line);
  fs.appendFileSync(log, request.method + '\n');
  if (request.id === undefined) return;
  const response = {jsonrpc:'2.0', id:request.id, result:{}};
  if (request.method === 'server/discover') {
    delete response.result;
    response.error = {code:-32601, message:'Method not found'};
  } else if (request.method === 'initialize') {
    response.result = {protocolVersion:'2025-11-25', capabilities:{tools:{}}, serverInfo:{name:'CM offline stub',version:'1'}};
  } else if (request.method === 'tools/list') {
    response.result = {tools:['ping','list_sessions'].map(name=>({name,description:name,inputSchema:{type:'object',properties:{}}}))};
  } else if (request.method === 'tools/call') {
    response.result = {content:[{type:'text',text:JSON.stringify({pong:true,uid:process.env.CM_TUI_SESSION_ID})}]};
  }
  setTimeout(()=>process.stdout.write(JSON.stringify(response) + '\n'),
    request.method==='tools/list'?Number(process.env.CM_AGY_STUB_DELAY_MS||0):0);
});
