// Adapted from AG-Design's 2026-12-01 offline probe, agy 1.5.21.
// Real agy agent loop and CM MCP; fake Gemini HTTP responses. No credentials.
const http = require('node:http');
const fs = require('node:fs');
const path = require('node:path');
const evidence = process.env.AGY_SMOKE_EVIDENCE;
if (!evidence) throw Error('AGY_SMOKE_EVIDENCE is required');
const requestLog = path.join(evidence, 'model-requests.jsonl');
const server = http.createServer((req, res) => {
  let body = '';
  req.on('data', chunk => { body += chunk; });
  req.on('end', () => {
    let request = {}; try { request = JSON.parse(body); } catch {}
    const contents = request.contents || [];
    const last = contents.at(-1) || {};
    const declarations = (request.tools || []).flatMap(t => t.functionDeclarations || []);
    const responses = contents.flatMap(c => c.parts || []).filter(p => p.functionResponse);
    fs.appendFileSync(requestLog, JSON.stringify({url:req.url, contents:contents.length,
      tools:(request.tools||[]).flatMap(t=>(t.functionDeclarations||[]).map(f=>f.name)),
      hasFunctionResponse:responses.length>0, last:JSON.stringify(last).slice(0,600)})+'\n');
    // Only retain the fake tool result, never request headers or environment.
    for (const response of responses) {
      fs.appendFileSync(path.join(evidence, 'tool-results.jsonl'), JSON.stringify(response) + '\n');
    }
    if (!/generateContent/i.test(req.url)) {
      res.writeHead(200, {'content-type':'application/json'});
      return res.end(JSON.stringify(/countTokens/.test(req.url) ? {totalTokens:42} : {models:[]}));
    }
    let part = {text:'CM offline smoke complete'};
    if (!JSON.stringify(last).includes('functionResponse')) {
      const eager = declarations.find(f => /mcp.*claude.manager.*ping/.test(f.name));
      // agy 1.5.21 exposes eager CM tools with a required UI-only
      // `toolSummary` parameter. Sending `{}` makes agy reject the call
      // before it reaches the MCP server (the runtime lane timeout). Keep
      // this fake provider aligned with that schema; the underlying stub
      // still receives a zero-argument ping.
      part = eager ? {functionCall:{name:eager.name,args:{toolSummary:'ping'}}}
        : {functionCall:{name:'call_mcp_tool',args:{ServerName:'claude-manager',ToolName:'ping',Arguments:{}}}};
    }
    const output = {candidates:[{content:{role:'model',parts:[part]},finishReason:'STOP',index:0}],
      usageMetadata:{promptTokenCount:100,candidatesTokenCount:5,totalTokenCount:105},modelVersion:'fake',responseId:'offline'};
    res.writeHead(200, {'content-type':'text/event-stream'});
    const reply=()=>res.end('data: '+JSON.stringify(output)+'\r\n\r\n');
    const delay=path.join(evidence,'delay-next-model');
    if(fs.existsSync(delay)){
      const requested=Number(fs.readFileSync(delay,'utf8'));
      fs.unlinkSync(delay);
      fs.writeFileSync(path.join(evidence,'model-delayed'),'yes');
      setTimeout(reply, Number.isFinite(requested) && requested > 0 ? Math.min(requested, 60000) : 12000);
    } else reply();
  });
});
server.listen(0, '127.0.0.1', () => {
  fs.writeFileSync(path.join(evidence,'model-port'),String(server.address().port));
});
