function configureLimits(m=projectsData,deliver=send){
 const save=$('saveLimits');
 if(!save)return;
 const cpus=$('cpuLimit'),engine=$('engineLimit'),budget=$('memoryLimit'),count=$('countLimit'),hint=$('budgetHint');
 // Keep a full-size budget in sync with the VM, but preserve a custom budget.
 function update(resizing){
  if(!engine.validity.valid){
   hint.textContent='Enter a whole number from 4,096 to '+Number(engine.max).toLocaleString('en-US')+' MiB for engine memory.';
   return;
  }
  const follow=resizing&&budget.valueAsNumber===Number(budget.max);
  const max=engine.valueAsNumber-2048;
  budget.max=max;
  if(follow)budget.value=max;
  hint.textContent='Workload range for this engine is 256–'+max.toLocaleString('en-US')+' MiB.';
 }
 engine.oninput=()=>update(true);
 update(false);
 save.onclick=()=>{
  if(![cpus,engine,budget,count].every(input=>!input||input.reportValidity()))return;
  const command='project-limits-'+count.valueAsNumber+'-'+budget.valueAsNumber+'-'+engine.valueAsNumber+(cpus?'-'+cpus.valueAsNumber:'');
  const resized=[engine,cpus].some(input=>input&&input.valueAsNumber!==Number(input.defaultValue));
  if(m?.engine_active&&resized)return reviewRestart(m,command,deliver);
  deliver(command);
 };
}
// The VM takes its size at boot. Name what stops before restarting it.
function reviewRestart(m,command,deliver){
 const running=(m.projects||[]).filter(p=>['ready','starting','waking'].includes(p.state));
 $('restartDetail').textContent=running.length?'The running engine has to restart to change its size. Cradle will stop '+(running.length===1?'this environment':'these '+running.length+' environments')+' and start '+(running.length===1?'it':'them')+' again:':'The running engine has to restart to change its size. No environments are running.';
 $('restartList').innerHTML=running.map(p=>'<li>'+escapeText(p.root.split('/').pop()+(p.branch?' · '+p.branch:''))+'</li>').join('');
 $('keepEngine').onclick=()=>$('restartReview').close();
 $('restartEngine').onclick=()=>{
  $('restartReview').close();
  deliver(command+'-restart');
  if($('projectNote'))$('projectNote').textContent='Restarting the engine…';
 };
 $('restartReview').showModal();
}

function reviewCancelStart(path,command,deliver=send){
 $('cancelStartPath').textContent=path;
 $('keepStarting').onclick=()=>$('cancelStartReview').close();
 $('cancelStart').onclick=()=>{$('cancelStartReview').close();deliver(command)};
 $('cancelStartReview').showModal();
}

function testControls(){
 const check=(ok,why)=>{if(!ok)throw Error('Desktop controls · '+why)};
 const id='env_0123456789abcdef';
 reviewControl({kind:'diagnosis',scope:'a-b',id,details:{root:'/tmp/example',first:'web',events:[],rows:[
  {service:'pdf',scope:'machine',status:'Running',depends_on:[]},
  {service:'web',scope:'worktree',status:'Readiness failed',retry:true,logs:['[redacted]'],depends_on:['example.pdf']},
 ]}});
 check(el.textContent.includes('First failure · web')&&el.textContent.includes('example.pdf')&&$('project-scope-a-b:retry1-'+id),'targeted retry');
 const placement={root:'/tmp/ledger',service:'pdf',restart:['pdf','web'],callers:['web'],left:400,additional_mib:128,running:true};
 reviewControl({kind:'placement',id,details:placement});
 check($('project-applyprivate-'+id)&&el.textContent.includes('128 MiB')&&el.textContent.includes('Dependent callers · web'),'impact review');
 reviewControl({kind:'placement',id,details:{...placement,blocked:'Wait for the current hold.'}});
 check(!$('project-applyprivate-'+id),'blocked apply');
 projectView='';
 projects({development:'/sample',projects:[],updated:true,labs:[],readiness:{platform:true,contexts:[{name:'<img>',address:'unix:///tmp/demo'}]}});
 check(projectView==='settings'&&!el.querySelector('img')&&$('runtime-local')&&$('runtime-download'),'runtime choices in empty setup');
 $('runtime-local').click();
 check($('runtimeReview').open&&['dmx-0.5.0-darwin-arm64.tar.gz','dmx-guest-0.5.0.tar.gz'].every(file=>$('runtimeSource').textContent.includes(file)),'runtime approval');
 $('skipRuntime').click();
 check(!$('runtimeReview').open&&!busy,'runtime cancellation');

}
function runtimeChoice(status){
 if(!status.platform)return '<p>Setup requires a supported Mac.</p>';
 const other=(status.contexts||[]).map(c=>'<p class="mono">'+escapeText(c.name+' · '+c.address)+'</p>').join('');
 return '<div class="livebox"><h3>Private dmx 0.5.0 · Free</h3><p class="mono">'+escapeText(status.address||'Local socket')+'</p>'+
  '<p>'+(status.last_checked?'Last successful check · Docker '+escapeText(status.last_checked):status.runtime_cached?'Archive available. Check that the private engine starts.':'Choose the verified download or select an existing Apple silicon archive.')+'</p>'+
  '<div class="tools">'+(status.runtime_cached?btn('runtime-check','Check readiness','primary'):'')+
  btn('runtime-download',status.runtime_cached?'Review reinstall':'Set up dmx',status.runtime_cached?'':'primary')+
  btn('runtime-local','Use local archive')+'</div></div>'+
  '<p>Cradle supports a private dmx engine. Your default Docker context stays unchanged.</p>'+
  (other?'<details><summary>Other local contexts</summary><p>These engines are unavailable for environments. Cradle requires an isolated socket and disk.</p>'+other+'</details>':'');
}
function configureRuntime(){
 for(const mode of ['check','download','local']){
  const button=$('runtime-'+mode);
  if(!button)continue;
  button.onclick=()=>{
   const check=mode==='check';
   $('runtimeTitle').textContent=check?'Check dmx readiness?':'Set up dmx 0.5.0?';
   $('runtimeSource').textContent=check?'Verify the two cached archives. No downloads are required.':
    (mode==='local'?'Select dmx-0.5.0-darwin-arm64.tar.gz with dmx-guest-0.5.0.tar.gz in the same folder.':'Download dmx and its Linux guest from cothis on GitHub (70 MB).')+
    ' If missing, Cradle downloads Docker CLI 28.3.3 from Docker and mkcert 1.4.4 from GitHub. It verifies checksums and saves the files in this manager’s private cache.';
   $('skipRuntime').onclick=()=>$('runtimeReview').close();
   $('acceptRuntime').textContent=check?'Check readiness':mode==='local'?'Choose and install':'Install and check';
   $('acceptRuntime').onclick=()=>{
    $('runtimeReview').close();
    send('project-runtime-'+mode);
    $('projectNote').textContent='Preparing a private test VM. Setup can take a few minutes…';
   };
   $('runtimeReview').showModal();
  };
 }
}

function privateOptions(p,action,updated,pending){
 if(!updated||pending||p.missing||!p.private_options?.length)return '';
 return '<details class="livebox"><summary>Change service sharing</summary><p>Review dependencies and estimated cost before switching to a private copy.</p><div class="tools">'+
  p.private_options.map((name,i)=>action('private'+i,'Review '+escapeText(name))).join('')+'</div></details>';
}
function reviewControl({kind,scope,id,details:d}){
 if(!/^env_[a-f0-9]{16}$/.test(id))throw Error('Invalid checkout');
 const action=(verb,label,style='')=>projectButton(scopePrefix(scope)+verb+'-'+id,label,style);
 const back=projectButton('list',projectView==='containers'?'Back to containers':'Back to environments');
 const placement=kind==='placement';
 tabs('projects');
 let body='';
 if(placement){
  body='<p class="mono">'+escapeText(d.root)+'</p><div class="livebox"><h3>'+escapeText(d.service)+' · Shared to private</h3>'+
   '<p>Dependent callers · '+escapeText(d.callers.join(', ')||'None')+'</p>'+
   '<p>Estimated additional memory · '+Number(d.additional_mib)+' MiB · '+Number(d.left)+' MiB available</p>'+
   (d.running?'<p>Applying this change briefly stops this environment and restarts its private services · '+escapeText(d.restart.join(', '))+'</p>':'<p>The new placement takes effect on the next start.</p>')+
   '<p>Other environments keep their current services. Persistent data stays on disk.</p></div>'+
   (d.blocked?'<p class="notice">'+escapeText(d.blocked)+'</p>':'')+
   '<div class="tools">'+back+(d.blocked?'':action('applyprivate',d.running?'Apply and restart environment':'Save placement','primary'))+'</div>';
 }else{
  body='<p class="mono">'+escapeText(d.root)+'</p>'+
   (d.first?'<p class="notice">First failure · '+escapeText(d.first)+'</p>':'')+
   '<p>Services appear in dependency order. Private log entries show categories only. Shared service logs stay hidden.</p>'+
   d.rows.map((r,i)=>'<div class="livebox"><div class="flex spread"><h3>'+escapeText(r.service)+' · '+escapeText(r.scope)+'</h3><b>'+escapeText(r.status)+'</b></div>'+
    '<p>'+(r.depends_on.length?'Depends on '+escapeText(r.depends_on.join(', ')):'No dependencies')+'</p>'+
    (r.logs?.length?'<details><summary>Redacted log</summary>'+r.logs.map(l=>'<p class="mono">'+escapeText(l)+'</p>').join('')+'</details>':'')+
    (r.retry?action('retry'+i,'Retry '+escapeText(r.service)+' readiness'):'')+'</div>').join('')+
   '<h3>Recent manager events</h3>'+d.events.map(l=>'<p class="mono">'+escapeText(l)+'</p>').join('')+
   (d.rolled_back?'<p>The failed start was rolled back. Retry starts only this checkout.</p>':'')+
   '<div class="tools">'+back+action('diagnose','Refresh')+(d.rolled_back?action('start','Retry this checkout','primary'):'')+'</div>';
 }
 el.innerHTML='<section class="panel pad"><h2>'+(placement?'Review placement':'Dependency health')+'</h2>'+body+'</section>';
 projectActions();
 window.scrollTo(0,0);
}
