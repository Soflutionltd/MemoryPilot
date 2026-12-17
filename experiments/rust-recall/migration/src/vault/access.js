"use strict";
const french = navigator.language.toLowerCase().startsWith("fr");
const tr = (en,fr) => french ? fr : en;
document.documentElement.lang = french ? "fr" : "en";
const root=document.querySelector("#settings");
const statusLine=document.querySelector("#status");
document.querySelector("#heading").textContent=tr("Memory access","Accès à la mémoire");
const make=(tag,label="")=>{const el=document.createElement(tag);el.textContent=label;return el};
const modes={
  Inherit:tr("Default","Par défaut"),
  Full:tr("Full access","Accès complet"),
  Custom:tr("Selected projects","Projets sélectionnés"),
  CustomFull:tr("All except…","Tous sauf…"),
  Blocked:tr("Blocked","Bloqué")
};
const rights={write:tr("Read and write","Lecture et écriture"),read:tr("Read only","Lecture seule"),deny:tr("No access","Aucun accès")};
function select(options,value){
  const box=make("select");
  for(const [key,text] of Object.entries(options))box.add(new Option(text,key));
  box.value=value;return box;
}
function render(model,draft=null){
  const section=make("section");
  const apps=make("section");
  apps.append(make("h2",tr("By application","Par application")));
  function row(parent,id,name,control,change,detail=""){
    const block=make("div");block.className=parent===apps&&id.includes("-")?"row rule":"row";
    const label=make("label",name);label.htmlFor=id;control.id=id;
    if(detail)label.append(make("small",detail));
    if(change)control.onchange=()=>request({revision:model.revision,change:change()},id);
    block.append(label,control);parent.append(block);
  }
  const toggle=make("input");toggle.type="checkbox";toggle.setAttribute("role","switch");toggle.checked=model.full;
  row(section,"default",tr("Full access by default","Accès complet par défaut"),toggle,()=>({type:"Default",full:toggle.checked}),tr("Authorized apps using the default can read and edit personal memory and all current and future projects when enabled.","Si activé, les applications autorisées qui suivent ce réglage peuvent lire et modifier la mémoire personnelle et tous les projets actuels et futurs."));
  if(!model.apps.length)apps.append(make("h2",tr("No authorized apps","Aucune application autorisée")));
  model.apps.forEach(({app,mode,rights:values},index)=>{
    const editing=draft?.app===app;
    if(editing){mode=draft.mode;values=draft.rights;}
    const choice=select(modes,mode);
    row(apps,"app"+index,app,choice,()=>({type:"Mode",app,mode:choice.value}),mode==="CustomFull"?tr("New projects are included.","Les nouveaux projets sont inclus."):mode==="Custom"?tr("New projects are excluded.","Les nouveaux projets sont exclus."):"");
    function edit(next,updated){
      const pending={app,mode:next,rights:updated};
      render(model,pending);
      statusLine.textContent=tr("Unsaved changes","Modifications non enregistrées");
      document.getElementById("app"+index)?.focus();
    }
    choice.onchange=()=>{
      const next=choice.value;
      if(next==="Custom"||next==="CustomFull"){
        const original=model.apps[index];
        edit(next,next===original.mode?[...original.rights]:model.scopes.map(()=>next==="Custom"?null:true));
      }else request({revision:model.revision,change:{type:"Mode",app,mode:next}},choice.id);
    };
    if(mode!=="Custom"&&mode!=="CustomFull")return;
    model.scopes.forEach((scope,i)=>{
      const name=scope==="Global"?tr("Personal memory","Mémoire personnelle"):scope.Project;
      const rule=select(rights,values[i]===null?"deny":values[i]?"write":"read");
      rule.setAttribute("aria-label",app+" / "+name);
      row(apps,"app"+index+"-"+i,name,rule,null);
      rule.onchange=()=>{
        const updated=[...values];updated[i]=rule.value==="deny"?null:rule.value==="write";
        edit(mode,updated);document.getElementById(rule.id)?.focus();
      };
    });
    if(editing){
      const buttons=make("div");buttons.className="row";
      const save=make("button",tr("Save access","Enregistrer les accès"));
      const cancel=make("button",tr("Cancel","Annuler"));
      cancel.onclick=()=>{render(model);statusLine.textContent=tr("Changes discarded","Modifications annulées");document.getElementById(choice.id)?.focus();};
      save.onclick=()=>request({revision:model.revision,change:{type:"Profile",app,full:mode==="CustomFull",rights:values}},choice.id);
      buttons.append(cancel,save);apps.append(buttons);
    }
  });
  if(draft){
    toggle.disabled=true;
    const prefix="app"+model.apps.findIndex(item=>item.app===draft.app);
    apps.querySelectorAll("select").forEach(box=>box.disabled=!box.id.startsWith(prefix+"-"));
  }
  const locked=make("section"),line=make("div");line.className="row";
  line.append(make("span",tr("Permanent deletion","Suppression définitive")),make("b",tr("Locked","Bloquée")));locked.append(line);
  root.replaceChildren(section,apps,locked);
}
async function request(payload={},focus=""){
  root.querySelectorAll("input,select,button").forEach(control=>control.disabled=true);
  statusLine.className="";statusLine.textContent=tr("Checking access…","Vérification de l’accès…");
  try{
    const response=await fetch("/access",{method:"POST",headers:{"Content-Type":"application/json","X-MemoryPilot":"panel"},body:JSON.stringify(payload)});
    if(!response.ok)throw new Error();
    render(await response.json());
    statusLine.textContent=focus?tr("Saved","Enregistré"):tr("Settings for this vault","Réglages de ce coffre");
    if(focus)document.getElementById(focus)?.focus();
  }catch{
    root.replaceChildren();statusLine.className="error";statusLine.textContent=tr("Access denied or settings changed. Reload to check.","Accès refusé ou réglages modifiés. Recharge la page pour vérifier.");
  }
}
request();
