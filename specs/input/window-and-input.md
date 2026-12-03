# Fenêtre, `WndProc` et capture des entrées

## Sous-classage unique de la fenêtre

Lors de l’initialisation sur le `HWND` de l’application hôte, `render-bridge` sous-classe la fenêtre **une seule fois** via `SetWindowLongPtrW(hwnd, GWLP_WNDPROC, ...)` et conserve le pointeur de l’ancienne procédure (`ORIG_WNDPROC`).

- Si le `HWND` change (recréation de fenêtre), l’ancien `HWND` est restauré avant de sous-classer le nouveau.
- À l’arrêt (`stop()`), `ORIG_WNDPROC` est restauré et le compteur `WNDPROC_IN_FLIGHT` est drainé avant tout déchargement DLL (voir [`architecture/lifecycle-and-safety.md`](../architecture/lifecycle-and-safety.md)).
- Le `WndProc` est encadré par `std::panic::catch_unwind` et appelle toujours `CallWindowProcW(ORIG_WNDPROC, ...)` pour les messages non bloqués.

---

## Raccourci d’ouverture : responsabilité du client

`render-bridge` ne choisit pas de touche fixe pour ouvrir ou fermer le menu.

- Dans `WndProc`, chaque transition clavier (`WM_KEYDOWN`, `WM_KEYUP`, `WM_SYSKEYDOWN`, `WM_SYSKEYUP`) est convertie en `KeyEvent` et poussée dans une file bornée/verrouillée.
- À la frame suivante, le client lit `ctx.key_events()`, détecte son propre raccourci et décide d’appeler ou non `ctx.menu(|ui| ...)`.

---

## Routage des entrées selon l’état du menu

L’état `menu_open` (atomique) reflète si le client a appelé `ctx.menu(...)` sur la dernière frame.

### Menu fermé (`menu_open == false`)
- **Aucun message n’est bloqué** : tous les événements souris, clavier et `WM_INPUT` passent immédiatement à `ORIG_WNDPROC`.
- Seules les transitions clavier sont copiées de manière non bloquante pour `ctx.key_events()`.

### Menu ouvert (`menu_open == true`)
1. Les messages souris, molette, clavier et texte (`WM_MOUSEMOVE`, `WM_LBUTTONDOWN`/`UP`, `WM_RBUTTONDOWN`/`UP`, `WM_MBUTTONDOWN`/`UP`, `WM_MOUSEWHEEL`, `WM_KEYDOWN`/`UP`, `WM_CHAR`, etc.) sont transmis à `ImGuiIO`.
2. **Raw Input (`WM_INPUT`)** : **non transmis** à l’application hôte tant que le menu est ouvert (bloque la rotation caméra sans jamais désinscrire le Raw Input de l’application).
3. **Messages souris** : **non transmis** à l’application hôte tant que le menu est ouvert.
4. **Messages clavier (`WM_KEYDOWN`/`UP`/`WM_CHAR`)** : bloqués lorsqu’ImGui les demande (`io.want_capture_keyboard()`), afin de permettre la saisie dans les champs texte du menu sans déclencher les touches du jeu.
   - *Exception :* les transitions clavier restent toujours enregistrées dans `key_events()` pour que le client puisse fermer son menu avec son raccourci même si ImGui capture le clavier.

---

## Gestion du curseur : séparation des responsabilités

Pour garantir que `render-bridge` reste **100 % indépendant de Minecraft et de GLFW** :

- **Ce que fait `render-bridge` (générique Win32)** :
  - bloque `WM_INPUT` et les messages souris dans `WndProc` quand `menu_open == true` ;
  - répond à `WM_SETCURSOR` (en zone client `HTCLIENT`) lorsque `menu_open == true` pour afficher le curseur Windows correspondant à l’état ImGui (`IDC_ARROW`, `IDC_IBEAM`, etc.) sans laisser l’hôte le cacher sur ce message.
- **Ce que fait le client hôte (ex. client Minecraft en `REN-8`)** :
  - lorsque l’application hôte verrouille/recapture activement la souris à chaque frame (cas de Minecraft via GLFW `GLFW_CURSOR_DISABLED` + `ClipCursor`), c’est le **client** — au moment où il bascule son état `menu_open` — qui demande au jeu de lâcher puis reprendre la souris (mode curseur normal côté jeu / `mc-bridge`).

Ce partage évite tout couplage de `render-bridge` à GLFW tout en garantissant que Minecraft ne recapture pas le curseur à la frame suivante.
