const french = {
  "Merge projects": "Fusionner des projets",
  "Memory rules": "Règles des souvenirs",
  "Individual rules": "Règles individuelles",
  "Reversible mode": "Mode réversible",
  "Reversible mode allows project changes, edits and archiving without prompts, even for pinned memories. It blocks permanent deletion and keeps archives while active.": "Le mode réversible permet de gérer les projets, de modifier et d’archiver sans confirmation, même pour les souvenirs épinglés. Il bloque la suppression définitive et conserve les archives tant qu’il est actif.",
  "Memory protection": "Protection de la mémoire",
  "Reading protection settings…": "Lecture des règles de protection…",
  "Automatic maintenance": "Entretien automatique",
  "Edits and organization": "Modifications et organisation",
  "Sensitive operations": "Opérations sensibles",
  "Automatic removals are recoverable for 90 days. All agents share a limit of 3 in 10 minutes and 10 in 24 hours.": "Les retraits automatiques sont récupérables pendant 90 jours. Tous les agents partagent une limite de 3 retraits en 10 minutes et de 10 en 24 heures.",
  "Only unchanged additions from the last 15 minutes.": "Uniquement les ajouts inchangés des 15 dernières minutes.",
  "Plain text only. Protected memories still require authentication.": "Texte simple uniquement. Les souvenirs protégés exigent toujours une authentification.",
  "Pinned, critical or maximum importance. Credentials are deleted permanently.": "Souvenirs épinglés, critiques ou d’importance maximale. Les identifiants sont supprimés définitivement.",
  "Every rule change requires authentication. Denying agent changes keeps this panel available.": "Chaque modification exige une authentification. Ce panneau reste accessible si tu refuses les modifications par les agents.",
  "The original stays accessible through the archive.": "L’original reste accessible dans la corbeille.",
  "Undo a recent AI mistake": "Annuler une erreur récente de l’IA",
  "Archive a replaced memory": "Archiver un souvenir remplacé",
  "Archive an exact duplicate": "Archiver un doublon exact",
  "Archive one ordinary memory": "Archiver un souvenir ordinaire",
  "Publish a task handoff": "Publier une passation entre agents",
  "Rate a memory": "Évaluer un souvenir",
  "Replace a memory": "Remplacer un souvenir",
  "Merge or archive in bulk": "Fusionner ou archiver en masse",
  "Unpin a memory": "Retirer une épingle",
  "Delete a protected memory": "Supprimer un souvenir protégé",
  "Delete several memories": "Supprimer plusieurs souvenirs",
  "Purge expired items and trash": "Purger les éléments expirés et la corbeille",
  "Change rules through an agent": "Modifier les règles via un agent",
  "Always allow": "Toujours autorisé",
  "Ask every time": "Toujours demander",
  "Deny": "Refusé",
  "These rules cover MemoryPilot requests. They do not prevent direct changes to files on disk. This local link expires after ten minutes.": "Ces règles couvrent les demandes adressées à MemoryPilot. Elles ne bloquent pas les modifications directes des fichiers sur disque. Le lien local expire après dix minutes.",
  "Confirm this change on your device.": "Confirme la modification sur ton appareil.",
  "Change refused. Your settings were kept.": "Modification refusée. Les réglages restent inchangés.",
  "Protection active · Reading and adding memories remain automatic.": "Protection active · La lecture et les nouveaux ajouts restent automatiques.",
  "Settings unavailable. Open a new protection link in MemoryPilot.": "Réglages indisponibles. Ouvre un nouveau lien de protection dans MemoryPilot."
};
const useFrench = navigator.language.toLowerCase().startsWith('fr');
const translate = text => useFrench ? french[text] ?? text : text;
if (useFrench) {
  document.documentElement.lang = 'fr';
  const walker = document.createTreeWalker(document.body, NodeFilter.SHOW_TEXT);
  while (walker.nextNode()) {
    const node = walker.currentNode;
    const label = node.nodeValue.trim();
    if (Object.hasOwn(french, label)) node.nodeValue = translate(label);
  }
}

const statusLine = document.querySelector('#status');
const controls = [...document.querySelectorAll('select')];
let current;

const individualRules = new Set(['replace', 'single', 'duplicate', 'replaced', 'critical', 'bulk', 'purge', 'unpin']);
function render(settings) {
  const reversible = settings.reversible === 'allow';
  document.querySelector('label[for="organize"]').textContent = translate(
    reversible ? 'Merge projects' : 'Merge or archive in bulk'
  );
  document.querySelector('#retention').hidden = reversible;
  for (const select of controls) {
    select.closest('.row').style.display = reversible && individualRules.has(select.id) ? 'none' : '';
    if (['correction', 'rating', 'handoff', 'organize'].includes(select.id)) {
      const ask = select.querySelector('option[value="ask"]');
      ask.hidden = ask.disabled = reversible;
      if (select.id === 'organize') {
        const allow = select.querySelector('option[value="allow"]');
        allow.hidden = !reversible;
        allow.disabled = !reversible || settings.critical === 'deny';
      }
    }
    select.value = settings[select.id];
    if (!select.value) throw new Error('Invalid setting');
  }
}

async function apply(change) {
  controls.forEach(control => { control.disabled = true; });
  statusLine.classList.remove('error');
  if (current) {
    render(current);
    statusLine.textContent = translate('Confirm this change on your device.');
  }
  try {
    const response = await fetch('/rules', {
      method: 'POST',
      headers: {'Content-Type':'application/json', 'X-MemoryPilot':'panel'},
      body: JSON.stringify(change),
      signal: AbortSignal.timeout(70000)
    });
    if (response.status === 403 && current) {
      statusLine.classList.add('error');
      statusLine.textContent = translate('Change refused. Your settings were kept.');
      return;
    }
    if (!response.ok) throw new Error('Unavailable');
    current = await response.json();
    render(current);
    statusLine.textContent = translate('Protection active · Reading and adding memories remain automatic.');
  } catch {
    current = undefined;
    statusLine.classList.add('error');
    statusLine.textContent = translate('Settings unavailable. Open a new protection link in MemoryPilot.');
  } finally {
    controls.forEach(control => { control.disabled = !current; });
  }
}
for (const select of controls) {
  select.addEventListener('change', () => apply({rule:select.id, mode:select.value}));
}
apply({});
