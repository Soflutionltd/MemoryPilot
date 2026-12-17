"use strict";
const byId=id=>document.getElementById(id);
const french=navigator.language.toLowerCase().startsWith("fr");
const tr=(en,fr)=>french?fr:en;
document.documentElement.lang=tr("en","fr");
const views=["list","pinned","revisit","archive"];
const labels=[tr("All notes","Toutes les notes"),tr("Pinned","Épinglées"),tr("To revisit","À revoir"),tr("Archive","Archives")];
const search=byId("search"), detail=byId("detail"), actions=byId("actions"), modal=byId("modal"), extra=byId("extra");
const empty=tr("No notes here yet.","Aucune note ici pour le moment.");
const more=tr("Show more","Afficher la suite");
const historyLabel=tr("View history","Historique");
const sourceLabel=tr("Original conversation","Conversation d’origine");
const errors={
 locked:tr("Locked. Wait 30 seconds before trying again.","Accès verrouillé. Attendez 30 secondes avant de réessayer."),
 conflict:tr("This note changed. Copy your draft before reloading.","La note a changé. Copiez votre brouillon avant de recharger."),
 secret:tr("Remove sensitive information before saving.","Retirez les données sensibles avant d’enregistrer."),
 denied:tr("Change not authorized.","Modification non autorisée."),
 invalid:tr("Check the fields and length.","Vérifiez les champs et leur longueur."),
 missing:tr("Source or note unavailable.","Source ou note indisponible.")
};
let project=null,view="list",selected=null,editing=false,requestNumber=0,selection=0,delay,noticeTimer,busy=false;
function node(tag,text,style){
 const element=document.createElement(tag);element.textContent=text;
 if(style)element.className=style;
 return element;
}
function notice(text){
 const status=byId("status");status.textContent=text;status.hidden=false;
 clearTimeout(noticeTimer);noticeTimer=setTimeout(()=>{status.hidden=true},5500);
}
function run(task){Promise.resolve().then(task).catch(error=>{
 const message=errors[error.message]||tr("Open Notes again in MemoryPilot.","Rouvrez Notes dans MemoryPilot.");
 if(modal.open)extra.append(node("p",message));else notice(message);
});}
function button(text,task,style){
 const control=node("button",text,style);
 control.type="button";control.onclick=()=>run(task);return control;
}
const session=Array.from(crypto.getRandomValues(new Uint8Array(32)),byte=>byte.toString(16).padStart(2,"0")).join("");
function lockScreen(){
 requestNumber++;selection++;document.body.classList.add("locked");selected=null;editing=false;modal.close();
 for(const container of [detail,actions,extra,byId("list"),byId("projects"),byId("views")])container.replaceChildren();
 search.value="";byId("total").textContent="";
}
async function api(args){
 const response=await fetch("/notes",{method:"POST",headers:{"Content-Type":"application/json","X-MemoryPilot":"notes","X-Notes-Session":session},body:JSON.stringify(args)});
 if(response.status===403){lockScreen();throw Error("locked");}
 const payload=await response.json();if(!response.ok)throw Error(payload.error);
 return payload;
}
function day(value){return new Date(value).toLocaleDateString(undefined,{month:"short",day:"numeric",year:"numeric"});}
function revisitDay(item){return item.revisit?day(item.revisit+"T12:00:00"):"";}
function canLeave(){
 if(busy)return false;
 if(editing&&!confirm(tr("Leave without saving?","Quitter sans enregistrer ?")))return false;
 editing=false;return true;
}
async function filter(next,name=null){
 if(!canLeave())return;project=name;view=next;selected=null;search.value="";selection++;await refresh();
}
function row(item,task){
 const control=button("",task,"item");
 control.append(node("time",new Date(item.updated).toDateString()===new Date().toDateString()?new Date(item.updated).toLocaleTimeString(undefined,{hour:"2-digit",minute:"2-digit"}):day(item.updated)),node("b",(item.pinned?"★ ":"")+item.title),node("p",item.preview),
 node("small",[item.project,revisitDay(item)].filter(Boolean).join(" · ")));
 return control;
}
async function refresh(offset=0){
 if(document.body.classList.contains("locked"))return;
 const turn=++requestNumber;
 const page=await api({action:"list",view,query:search.value,offset,...(project?{project}:{})});
 if(turn!==requestNumber)return;
 byId("views").replaceChildren(...views.map((name,index)=>{
 const control=button(labels[index],()=>filter(name),!project&&view===name?"active":"");
 control.append(node("small",page.counts[index]));return control;
 }));
 byId("projects").replaceChildren(...page.projects.map(name=>button(name,()=>filter("list",name),project===name?"active":"")));
 byId("total").textContent=String(page.total)+" · "+(project||labels[views.indexOf(view)]);
 const list=byId("list");
 if(!offset)list.replaceChildren();else list.querySelector(".more")?.remove();
 for(const item of page.notes){
 const control=row(item,()=>choose(item.id));control.dataset.id=item.id;
 control.classList.toggle("active",item.id===selected?.id);list.append(control);
 }
 const next=offset+page.notes.length;
 if(next<page.total)list.append(button(more,()=>refresh(next),"more"));
 if(!page.total)list.append(node("p",empty,"muted"));
 if(!editing&&!offset){
 if(!page.total){selected=null;actions.replaceChildren();detail.replaceChildren(node("p",empty));}
 else {
 const current=page.notes.find(item=>item.id===selected?.id);
 if(!current||current.revision!==selected.revision)await choose(current?.id||page.notes[0].id,false);
 }
 }
}
async function choose(id,focus=true){
 if(!canLeave())return;
 const turn=++selection;
 const item=await api({action:"read",id});
 if(turn!==selection||editing)return;
 selected=item;show();
 if(focus)document.body.classList.add("viewing");
}
function back(){
 if(!canLeave())return;document.body.classList.remove("viewing");
 if(selected)show();else run(()=>refresh());
}
function show(){
 const item=selected;
 for(const entry of document.querySelectorAll(".item[data-id]"))entry.classList.toggle("active",entry.dataset.id===item.id);
 actions.replaceChildren(button("‹ Notes",()=>{document.body.classList.remove("viewing");search.focus();},"return"),
 button(item.pinned?tr("Unpin","Désépingler"):tr("Pin","Épingler"),()=>save({...item,pinned:!item.pinned})),
 button(revisitDay(item)||tr("Revisit","À revoir"),()=>revisit(item)),
 button(tr("Edit","Modifier"),()=>editor(item)),
 button(item.archived?tr("Restore","Restaurer"):tr("Archive","Archiver"),()=>save({...item,archived:!item.archived})));
 detail.replaceChildren(node("h3",item.project||"Notes"),node("h2",item.title),node("small",new Date(item.created).toLocaleString()),node("p",item.body));
 if(item.source)detail.append(button(sourceLabel,()=>openExtra("source",item),"accent"));
 const foot=node("footer","");foot.append(node("small",tr("Saved locally","Enregistrée localement")),button(historyLabel,()=>openExtra("history",item)));
 detail.append(foot);
}
async function save(fields){
 if(busy)return;
 busy=true;
 try{
 const saved=await api({...fields,action:fields.id?"edit":"create"});
 editing=false;selected=saved;selection++;
 if(modal.open)modal.close();
 if(saved.archived!== (view==="archive") || project&&saved.project!==project || view==="pinned"&&!saved.pinned || view==="revisit"&&!saved.revisit){
 project=null;view=saved.archived?"archive":"list";
 }
 search.value="";show();await refresh();
 }finally{busy=false;}
}
function editor(item){
 if(!canLeave())return;
 editing=true;selection++;document.body.classList.add("viewing");
 const title=node("input",""),body=node("textarea",""),folder=node("input","");
 title.value=item?.title||"";body.value=item?.body||"";folder.value=item?.project??project??"";
 title.maxLength=240;body.maxLength=65536;folder.maxLength=120;
 const label=(name,field)=>{const wrapper=node("label",name);wrapper.append(field);return wrapper;};
 detail.replaceChildren(label(tr("Title","Titre"),title),label(tr("Project (optional)","Projet (facultatif)"),folder),label("Note",body));
 actions.replaceChildren(button(tr("Cancel","Annuler"),back),button(tr("Save","Enregistrer"),async()=>{
 if(!title.value.trim()||!body.value.trim())throw Error("invalid");
 await save({...item,title:title.value,body:body.value,project:folder.value});
 },"primary"));title.focus();
}
function dialog(title){
 byId("modalTitle").textContent=title;extra.replaceChildren();if(!modal.open)modal.showModal();
}
function revisit(item){
 dialog(tr("Revisit on","À revoir le"));
 const date=node("input","");date.type="date";date.value=item.revisit||"";
 date.setAttribute("aria-label",byId("modalTitle").textContent);
 const set=value=>{modal.close();return save({...item,revisit:value});};
 extra.append(date,button(tr("Save","Enregistrer"),()=>{if(!date.value){date.reportValidity();return;}return set(date.value);},"primary"));
 date.required=true;
 if(item.revisit)extra.append(button(tr("Remove date","Retirer la date"),()=>set(null)));
}
async function openExtra(action,item,offset=0){
 if(!offset)dialog(action==="source"?sourceLabel:historyLabel);
 const page=await api({action,id:item.id,offset});
 if(!modal.open)return;
 extra.querySelector(".more")?.remove();
 if(action==="source"){
 for(const message of page.messages){
 extra.append(node("b",message.role==="user"?tr("You","Vous"):tr("Assistant","Assistant")),node("p",message.text));
 }
 }else{
 for(const version of page.notes)extra.append(row(version,async()=>{
 const old=await api({action:"read",id:item.id,revision:version.revision});
 extra.replaceChildren(node("small",new Date(old.updated).toLocaleString()),node("h2",old.title),node("p",old.body),button(historyLabel,()=>openExtra(action,item)));
 }));
 }
 const next=action==="source"?page.next:offset+page.notes.length<page.total?offset+page.notes.length:null;
 if(next!=null)extra.append(button(more,()=>openExtra(action,item,next),"more"));
}
byId("close").textContent=tr("Close","Fermer");byId("close").onclick=()=>modal.close();
byId("projectsLabel").textContent=tr("Projects","Projets");byId("local").textContent=tr("On this device","Sur cet appareil");
byId("newNote").textContent=tr("+ New note","+ Nouvelle note");byId("newNote").onclick=()=>editor(null);
byId("order").textContent=tr("Refresh","Actualiser");byId("order").onclick=()=>run(async()=>{if(!editing){selected=null;await refresh();}});
search.placeholder=tr("Search notes","Rechercher une note");search.setAttribute("aria-label",search.placeholder);
search.oninput=()=>{clearTimeout(delay);delay=setTimeout(()=>run(()=>refresh()),180);};
window.addEventListener("keydown",event=>{if((event.metaKey||event.ctrlKey)&&event.key.toLowerCase()==="k"&&!modal.open&&!editing){event.preventDefault();document.body.classList.remove("viewing");search.focus();}});
window.addEventListener("beforeunload",event=>{if(editing){event.preventDefault();event.returnValue=true;}});
window.addEventListener("focus",()=>{if(!editing&&!modal.open&&!busy)run(()=>refresh());});
byId("unlock").textContent=tr("Unlock","Déverrouiller");
byId("unlock").onclick=()=>run(async()=>{
 byId("unlock").disabled=true;
 try{
 await api({action:"unlock"});
 document.body.classList.remove("locked");
 await refresh();
 }finally{byId("unlock").disabled=false;}
});
byId("lock").textContent=tr("Lock","Verrouiller");
byId("lock").onclick=()=>run(async()=>{
 if(!canLeave())return;
 try{await api({action:"lock"});}finally{lockScreen();}
});
