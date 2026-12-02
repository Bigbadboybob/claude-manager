// Very small VT renderer: enough cursor movement/erase handling to dump what the terminal shows.
const fs=require('fs'); const [,,file,W,H]=process.argv; const w=+W,h=+H;
const s=fs.readFileSync(file,'utf8'); const blank=()=>Array(w).fill(' ');
let main=Array.from({length:h},blank), alt=Array.from({length:h},blank), g=main, scroll=[], r=0,c=0, top=0, bot=h-1, saved=[0,0];
const up=()=>{ if(g===main&&top===0) scroll.push(g[top].join('').trimEnd()); g.splice(top,1); g.splice(bot,0,blank()); };
const lf=()=>{ if(r===bot) up(); else r=Math.min(h-1,r+1); };
for(let i=0;i<s.length;){ const ch=s[i];
 if(ch==='\x1b'){ const n=s[i+1];
  if(n==='['){ let j=i+2; while(j<s.length && !/[@-~]/.test(s[j])) j++; const raw=s.slice(i+2,j), f=s[j]; const priv=/^[?<>=]/.test(raw); const a=raw.replace(/[?<>=]/,'').split(';').map(x=>parseInt(x)||0); const k=a[0]||1;
   if(priv){ if(/^\?(1049|1047|47)$/.test(raw)){ if(f==='h'){alt=Array.from({length:h},blank);g=alt;r=0;c=0;} else if(f==='l'){g=main;} } }
   else if(f==='A') r=Math.max(0,r-k); else if(f==='B') r=Math.min(h-1,r+k); else if(f==='C') c=Math.min(w-1,c+k); else if(f==='D') c=Math.max(0,c-k);
   else if(f==='E'){r=Math.min(h-1,r+k);c=0} else if(f==='F'){r=Math.max(0,r-k);c=0} else if(f==='G') c=k-1; else if(f==='d') r=k-1;
   else if(f==='H'||f==='f'){r=Math.min(h-1,(a[0]||1)-1);c=Math.min(w-1,(a[1]||1)-1)}
   else if(f==='J'){ const m=a[0]; if(m===2){for(let y=0;y<h;y++)g[y]=blank()} else if(m===3){scroll=[]} else if(m===0){for(let x=c;x<w;x++)g[r][x]=' ';for(let y=r+1;y<h;y++)g[y]=blank()} else {for(let y=0;y<r;y++)g[y]=blank()} }
   else if(f==='K'){ const m=a[0]; if(m===0)for(let x=c;x<w;x++)g[r][x]=' '; else if(m===1)for(let x=0;x<=c;x++)g[r][x]=' '; else g[r]=blank(); }
   else if(f==='X'){for(let x=c;x<Math.min(w,c+k);x++)g[r][x]=' '} else if(f==='P'){g[r].splice(c,k);while(g[r].length<w)g[r].push(' ')} else if(f==='@'){for(let q=0;q<k;q++){g[r].splice(c,0,' ');g[r].pop()}}
   else if(f==='L'){for(let q=0;q<k;q++){g.splice(bot,1);g.splice(r,0,blank())}} else if(f==='M'){for(let q=0;q<k;q++){g.splice(r,1);g.splice(bot,0,blank())}}
   else if(f==='S'){for(let q=0;q<k;q++)up()} else if(f==='r'){top=(a[0]||1)-1;bot=(a[1]||h)-1;r=0;c=0}
   i=j+1; continue; }
  if(n===']'||n==='P'||n==='_'||n==='^'){ let j=i+2; while(j<s.length && s[j]!=='\x07' && !(s[j]==='\x1b'&&s[j+1]==='\\')) j++; i=j+(s[j]==='\x07'?1:2); continue; }
  if(n==='7'){saved=[r,c];i+=2;continue} if(n==='8'){[r,c]=saved;i+=2;continue} if(n==='M'){ if(r===top){g.splice(bot,1);g.splice(top,0,blank())} else r--; i+=2; continue}
  i+= (/[()#]/.test(n)?3:2); continue; }
 if(ch==='\r'){c=0;i++;continue} if(ch==='\n'){lf();i++;continue} if(ch==='\b'){c=Math.max(0,c-1);i++;continue} if(ch<' '){i++;continue}
 const cp=s.codePointAt(i), t=String.fromCodePoint(cp); if(c>=w){c=0;lf()} g[r][c]=t; c+= (cp>=0x1f300&&cp<0x1faff)?2:1; i+=t.length; }
const out=g.map(l=>l.join('').trimEnd()); console.log('--- scrollback('+scroll.length+')'); console.log(scroll.slice(-60).join('\n')); console.log('--- screen '+(g===alt?'ALT':'MAIN')); console.log(out.join('\n').replace(/\n+$/,''));
