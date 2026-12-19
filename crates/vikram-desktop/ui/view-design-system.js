(function(){ "use strict"; window.VK_MODULES=window.VK_MODULES||{}; const K=window.VKKit;
  function build(vk){ const root=K.makeNode('div','view-body');
    root.appendChild(K.sectionBlock('Buttons', [K.toolbar([K.button('Primary',{primary:true}), K.button('Secondary',{}), K.button('Danger',{danger:true}), K.button('Small',{small:true,primary:true})])]));
    root.appendChild(K.sectionBlock('Pills / badges', [K.toolbar([K.pill('Enabled','on'), K.pill('Disabled',''), K.badge('info','info'), K.badge('warn','warn')])]));
    root.appendChild(K.sectionBlock('Fields', [ (function(){ const c=K.makeNode('div','card'); const b=K.makeNode('div','card-body'); const f1=K.field({label:'Text field', placeholder:'Type here'}); const f2=K.field({label:'Select', kind:'select', value:'a', options:[{value:'a',label:'Option A'},{value:'b',label:'Option B'}]}); const f3=K.field({label:'Textarea', kind:'textarea', rows:4, placeholder:'Multiline'}); b.appendChild(f1.wrap); b.appendChild(f2.wrap); b.appendChild(f3.wrap); c.appendChild(b); return c; })() ]));
    root.appendChild(K.sectionBlock('Empty state', [K.emptyState('shapes','Nothing here yet','This is the standard empty state component.')]));
    root.appendChild(K.sectionBlock('Banner', [K.banner('info','Info banner','Used for honest unavailable states and guidance.'), K.banner('warn','Warning banner','Used for load issues and risky actions.')]));
    root.appendChild(K.sectionBlock('Code block', [K.codeBlock('{\n  "example": true,\n  "source": "Vikram design system"\n}')]));
    root.appendChild(K.banner('info','Purpose','This page is a local UI reference for the Tauri desktop port. It uses real UI components, not mock backend data.'));
    return root; }
  window.VK_MODULES['design-system']={icon:'shapes',title:'Design system',sub:'UI components and visual reference used by the desktop app.',build:build};
})();