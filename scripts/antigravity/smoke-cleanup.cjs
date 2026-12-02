const fs = require('node:fs');
const wait = ms => new Promise(resolve => setTimeout(resolve, ms));

function processInfo(pid) {
  try {
    const fields = fs.readFileSync(`/proc/${pid}/stat`, 'utf8').split(') ').slice(1).join(') ').split(' ');
    return {pid, group:Number(fields[2]), state:fields[0], start:fields[19]};
  } catch { return null; }
}

// PTY sessions may lead a separate process group from the scratch daemon.
// Snapshot only our launched children's descendants before asking CM to kill
// sessions, so a reparented MCP child cannot keep writing into the HOME.
function ownedProcesses(children) {
  const found = new Map();
  function visit(pid) {
    if(found.has(pid))return;
    const info = processInfo(pid);
    if(!info)return;
    found.set(pid, info);
    let descendants = '';
    try { descendants = fs.readFileSync(`/proc/${pid}/task/${pid}/children`, 'utf8'); } catch {}
    for(const child of descendants.trim().split(/\s+/).filter(Boolean))visit(Number(child));
  }
  for(const child of children)if(child.pid)visit(child.pid);
  return [...found.values()];
}

async function stopProcesses(children, owned, diagnostic) {
  const ownGroup = processInfo(process.pid)?.group;
  const live = info => { const now = processInfo(info.pid); return now && now.start === info.start && !['Z','X'].includes(now.state); };
  // Signal every owned process group while a member still has its captured
  // kernel birth time; also cover descendants that changed groups meanwhile.
  for(const group of new Set(owned.filter(live).map(info => info.group))) {
    if(group > 1 && group !== ownGroup)try { process.kill(-group, 'SIGKILL'); } catch {}
  }
  for(const info of owned)if(live(info))try { process.kill(info.pid, 'SIGKILL'); } catch {}
  await Promise.all(children.map(child => new Promise(resolve => {
    if(child.exitCode !== null || child.signalCode !== null)return resolve();
    const finish = () => { clearTimeout(timer); child.removeListener('close', finish); child.removeListener('error', finish); resolve(); };
    const timer = setTimeout(() => { diagnostic('child exit wait timed out: '+child.pid); finish(); }, 5000);
    child.once('close', finish); child.once('error', finish);
  })));
  const deadline = Date.now()+5000;
  while(owned.some(live) && Date.now()<deadline)await wait(50);
  if(owned.some(live))diagnostic('process group exit wait timed out');
}

async function removeScratch(scratch, diagnostic) {
  let error;
  for(let attempt=0;attempt<10;attempt++) {
    try { fs.rmSync(scratch, {recursive:true, force:true}); return; }
    catch(failure) {
      error = failure;
      if(!['ENOTEMPTY','EBUSY','EPERM'].includes(error.code))break;
      await wait(100);
    }
  }
  diagnostic(`scratch cleanup: ${error?.code}: ${error?.message}; path=${scratch}`);
}

module.exports = {ownedProcesses, stopProcesses, removeScratch};
