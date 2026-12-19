(function(){ "use strict"; window.VK_MODULES=window.VK_MODULES||{}; const K=window.VKKit;
  const S={open:false, q:'', idx:0, items:[]};
  function el(id){ return document.getElementById(id); }
  function ensure(){ let root=el('palette-root'); if(root) return root; root=document.createElement('div'); root.id='palette-root'; root.className='palette-root'; root.hidden=true; document.body.appendChild(root); return root; }
  function commands(vk){ const items=[]; const add=(group,label,desc,run,icon)=>items.push({group,label,desc,run,icon:icon||'dot-grid'});
    add('Navigation','New session','Start a fresh chat session', ()=>vk.newSession(),'plus');
    add('Navigation','Command center','Runtime overview', ()=>vk.setView('command-center'),'activity');
    add('Navigation','Capabilities','Skills, tools, plugins', ()=>vk.setView('capabilities'),'shapes');
    add('Navigation','Connections','MCP and platform connections', ()=>vk.setView('connections'),'plug');
    add('Navigation','Messaging','Gateway messaging platforms', ()=>vk.setView('messaging'),'message-square');
    add('Navigation','Webhooks / Triggers','Trigger list and manual fire', ()=>vk.setView('webhooks'),'webhook');
    add('Navigation','Inbox','Daemon notices', ()=>vk.setView('inbox'),'inbox');
    add('Navigation','Artifacts','Workspace artifacts', ()=>vk.setView('artifacts'),'files');
    add('Navigation','Scheduled jobs','Cron jobs', ()=>vk.setView('cron'),'watch-smart');
    add('Navigation','Profiles / Bots','Bot profiles and souls', ()=>vk.setView('profiles'),'bot');
    add('Navigation','Agents','Rosters, hives, tasks', ()=>vk.setView('agents'),'users');
    add('Navigation','Starmap','Runtime object graph', ()=>vk.setView('starmap'),'orbit');
    add('Navigation','Import session','Import external transcript', ()=>vk.setView('session-import'),'cloud-download-badge');
    add('Navigation','Design system','UI reference', ()=>vk.setView('design-system'),'shapes');
    add('Settings','Settings: About','About and status', ()=>vk.openSettings('about'),'settings');
    add('Settings','Settings: Model','Model/provider config', ()=>vk.openSettings('config-model'),'sparkles');
    add('Settings','Settings: Keys / Env','Environment keys', ()=>vk.openSettings('keys'),'key');
    add('Settings','Settings: Usage','Usage totals', ()=>vk.openSettings('usage'),'activity');
    add('Settings','Settings: System','System info', ()=>vk.openSettings('system'),'monitor');
    add('Settings','Settings: Shortcuts','Keyboard shortcuts', ()=>vk.openSettings('keybinds'),'command');
    add('Actions','Refresh sessions','Reload session list', ()=>vk.refreshSessions(),'refresh-cw');
    add('Actions','Toggle sidebar','Show/hide sidebar', ()=>vk.toggleSidebar(),'panel-left');
    add('Actions','Toggle right panel','Show/hide details', ()=>vk.toggleRightPanel(),'panel-right');
    (vk.state.sessions||[]).slice(0,30).forEach(function(s){ add('Sessions', s.title||'Session', s.id, ()=>vk.openSession(s.id), 'message-square'); });
    return items;
  }
  function filtered(vk){ const q=S.q.trim().toLowerCase(); const all=commands(vk); if(!q) return all; return all.filter(function(it){ return (it.label+' '+it.desc+' '+it.group).toLowerCase().indexOf(q)!==-1; }); }
  function render(vk){ const root=ensure(); root.hidden=!S.open; root.textContent=''; if(!S.open) return; const panel=K.makeNode('div','palette-panel'); const input=document.createElement('input'); input.className='palette-input'; input.placeholder='Go to view, setting, session, or action…'; input.value=S.q; input.addEventListener('input', function(e){ S.q=e.target.value; S.idx=0; render(vk); setTimeout(function(){ const i=root.querySelector('.palette-input'); if(i){ i.focus(); i.selectionStart=i.selectionEnd=i.value.length; } },0); });
    input.addEventListener('keydown', function(e){ if(e.key==='ArrowDown'){ e.preventDefault(); S.idx=Math.min(S.idx+1, S.items.length-1); render(vk); } else if(e.key==='ArrowUp'){ e.preventDefault(); S.idx=Math.max(S.idx-1,0); render(vk); } else if(e.key==='Enter'){ e.preventDefault(); const it=S.items[S.idx]; if(it){ close(); it.run(); } } else if(e.key==='Escape'){ e.preventDefault(); close(); } });
    panel.appendChild(input);
    const list=K.makeNode('div','palette-list'); S.items=filtered(vk); if(!S.items.length) list.appendChild(K.makeNode('div','palette-empty','No matches.'));
    S.items.slice(0,60).forEach(function(it,i){ const row=K.makeNode('button','palette-item'+(i===S.idx?' is-active':'')); row.type='button'; row.appendChild(K.icon(it.icon||'dot-grid',14)); const text=K.makeNode('div','palette-item-text'); text.appendChild(K.makeNode('div','palette-item-label',it.label)); text.appendChild(K.makeNode('div','palette-item-desc',it.group + (it.desc?' · '+it.desc:''))); row.appendChild(text); row.addEventListener('mouseenter', function(){ S.idx=i; Array.prototype.forEach.call(list.querySelectorAll('.palette-item'), function(n,ni){ n.classList.toggle('is-active', ni===i); }); }); row.addEventListener('click', function(){ close(); it.run(); }); list.appendChild(row); }); panel.appendChild(list); root.appendChild(panel); root.onclick=function(e){ if(e.target===root) close(); }; setTimeout(function(){ input.focus(); },0); }
  function open(vk){ S.open=true; S.q=''; S.idx=0; render(vk||window.VK); }
  function close(){ S.open=false; render(window.VK); }
  function toggle(vk){ if(S.open) close(); else open(vk); }
  window.VKPalette={open:open, close:close, toggle:toggle};
  window.addEventListener('keydown', function(e){ const mod=e.ctrlKey||e.metaKey; const key=String(e.key||'').toLowerCase(); if(!mod) return;
    if(key==='k' || key==='p'){ e.preventDefault(); toggle(window.VK); }
    else if(key===','){ e.preventDefault(); window.VK && window.VK.openSettings('about'); }
    else if(key==='.'){ e.preventDefault(); window.VK && window.VK.setView('command-center'); }
    else if(key==='b'){ e.preventDefault(); window.VK && window.VK.toggleSidebar(); }
    else if(key==='j'){ e.preventDefault(); window.VK && window.VK.toggleRightPanel(); }
    else if(key==='/' || e.key==='?'){ e.preventDefault(); window.VK && window.VK.openSettings('keybinds'); }
  });
})();
