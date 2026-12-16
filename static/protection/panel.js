const french = {
  "Memory protection": "Protection de la mémoire",
  "Reading protection settings…": "Lecture des règles de protection…",
  "Always locked": "Toujours verrouillé",
  "Delete memories or clear the archive": "Supprimer des souvenirs ou vider la corbeille",
  "Local authentication is required for every request.": "Une authentification locale est requise à chaque demande.",
  "Locked": "Verrouillé",
  "Change protection settings": "Modifier les règles de protection",
  "Only you can approve a change on this device.": "Chaque modification doit être validée sur cet appareil.",
  "AI corrections": "Corrections de l’IA",
  "Undo a recent mistake": "Annuler une erreur récente",
  "One original addition, within 15 minutes. Pinned, edited and sensitive memories are excluded. Recoverable for 90 days.": "Un seul ajout dans les 15 minutes. Les souvenirs épinglés, modifiés et les identifiants sont exclus. Récupération possible pendant 90 jours.",
  "Always allow": "Toujours autorisé",
  "Ask every time": "Toujours demander",
  "Deny": "Refusé",
  "Require authentication": "Demander une authentification",
  "Replace a memory": "Remplacer un souvenir",
  "Only plain text edits can be exempted.": "Seules les modifications de texte simple peuvent être dispensées.",
  "Merge or archive in bulk": "Fusionner ou archiver en masse",
  "Unpin a memory": "Retirer une épingle",
  "On": "Activé",
  "Off": "Désactivé",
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
  for (const button of document.querySelectorAll('[aria-label]')) {
    button.setAttribute('aria-label', translate(button.getAttribute('aria-label')));
  }
}

const statusLine = document.querySelector('#status');
const controls = [...document.querySelectorAll('button, select')];
const correction = document.querySelector('#correction');
let current;

function render(settings) {
  correction.value = settings.correction;
  for (const button of document.querySelectorAll('button')) {
    button.setAttribute('aria-checked', String(settings[button.id]));
    button.textContent = translate(settings[button.id] ? 'On' : 'Off');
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
correction.addEventListener('change', () => apply({rule:'correction', mode:correction.value}));
for (const button of document.querySelectorAll('button')) {
  button.addEventListener('click', () => apply({rule:button.id, enabled:!current[button.id]}));
}
apply({});
