function configurationPanel(){
 return '<section class="panel pad"><h2>Compose configuration</h2>'+
 '<p>Review each file separately. Changes take effect when you approve the checkout again.</p>'+
 '<div class="tools">'+projectButton('config-project','Edit project policy')+
 projectButton('config-machine','Edit machine catalog')+'</div></section>';
}
function showConfiguration(m){
 tabs('projects');
 const reviewing=!!m.approval, title=m.machine?'Machine sharing catalog':'Project policy';
 const before=m.original??'';
 const identical=before===m.draft;
 const comparison=()=>{
  const old=before.split('\n'),next=m.draft.split('\n');
  let a=0,b=0;
  while(a<old.length&&old[a]===next[a])a++;
  while(b<Math.min(old.length,next.length)-a && old.at(-1-b)===next.at(-1-b))b++;
  const rows=(list,code,color)=>list.map(line=>'<div style="background:'+color+'">'+code+' '+escapeText(line)+'</div>').join('');
  return '<h3>'+(m.original===null?'Create file':'Proposed changes')+'</h3>'+
   '<pre class="policy-diff" style="white-space:pre-wrap;overflow-wrap:anywhere;font-size:12px;line-height:1.65">'+
   rows(old.slice(Math.max(0,a-2),a),' ','transparent')+
   rows(m.original===null?[]:old.slice(a,old.length-b),'−','#fbe7df')+
   rows(next.slice(a,next.length-b),'+','#def5e8')+
   rows(next.slice(next.length-b,next.length-b+2),' ','transparent')+'</pre>';
 };
 el.innerHTML=heading('Compose configuration',title,m.machine?
  'Only this manager uses these provider definitions. Settings controls capacity. The example budget is descriptive.':
  'This writes cradle.toml in the selected Git checkout. Compose and Git metadata stay unchanged.','')+
  '<section class="panel pad project"><p class="mono">'+escapeText(m.path)+'</p>'+
  (m.error?'<p class="notice" role="alert">'+escapeText(m.error)+'</p>':'')+
  (reviewing?comparison():'<label for="policyText">'+(m.original===null?'Proposed file':'Current file')+'</label>'+
   '<textarea id="policyText" spellcheck="false" maxlength="65536" style="display:block;width:100%;height:43vh;padding:12px;margin:12px 0;font:13px/1.5 ui-monospace,monospace;resize:vertical;border-radius:8px"></textarea>')+
  '<p class="tip">Keep credentials out of these files. Saving never starts a service.</p></section>'+
  '<div class="tools review">'+projectButton('list','Cancel')+(reviewing?
   projectButton('config-edit','Back to edit')+(identical?'No changes':projectButton('config-save',m.machine?'Approve and save catalog':'Approve and save project','primary')):
   btn('comparePolicy','Review changes','primary'))+'</div>';
 projectActions();
 if(!reviewing){
  $('policyText').value=m.draft;
  $('comparePolicy').onclick=()=>{
   const text=$('policyText').value;
   if(new TextEncoder().encode(text).length>65536){$('policyText').setCustomValidity('Keep the file under 64 KiB.');$('policyText').reportValidity();return}
   send('project-config-preview-'+text);
  };
 }
}
