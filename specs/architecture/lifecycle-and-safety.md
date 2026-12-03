# Cycle de vie, concurrence et sûreté DLL

`render-bridge` tourne dans un processus hôte (ex. JVM/Minecraft) depuis une DLL injectée que le client doit pouvoir **arrêter puis décharger (`FreeLibrary`)** sans provoquer de crash.

---

## Machine à états globale

L’état global est gouverné par un automate atomique (`AtomicU8`) :

```text
Idle ──install()──► Active ──stop()──► Stopping ──(cleanup + drain)──► Idle
```

- **`Idle`** : aucun hook actif, aucune ressource GPU allouée.
- **`Active`** : hook de présentation posé, callback installé. L’initialisation lazy du contexte ImGui, du présentateur GL et du sous-classage `WndProc` a lieu sur le premier passage exploitable dans le hook (sur le render thread).
- **`Stopping`** : les nouveaux passages dans le hook ne lancent plus le callback client ; le premier passage disponible sur le render thread détruit les ressources GPU/ImGui et signale la complétion.

Transitions protégées par un mutex de contrôle (`CONTROL_LOCK`) pour sérialiser `install()` et `stop()` si appelés concurremment.

---

## Libération des ressources OpenGL sur le bon thread

**Contrainte critique :** un objet OpenGL (VAO, VBO, shaders, texture d’atlas de police) **ne peut pas** être détruit depuis le thread du client qui appelle `stop()` : le contexte OpenGL appartient au render thread du jeu.

### Protocole d’arrêt (`stop()`)
1. `stop()` passe l’état de `Active` → `Stopping`.
2. **Restauration du hook `WndProc`** : l’ancien `WndProc` est restauré sur le `HWND` connu, puis on attend que le compteur atomique `WNDPROC_IN_FLIGHT` atteigne `0`.
3. **Destruction GPU sur le render thread** :
   - Si le présentateur OpenGL a été initialisé, `stop()` attend sur une `Condvar` (avec **timeout**, ex. `2s`) que le prochain appel à `wglSwapBuffers` voie l’état `Stopping`, exécute `presenter.destroy()` + drop du contexte ImGui dans le contexte OpenGL actif, puis signale la `Condvar`.
   - Si le timeout expire (fenêtre minimisée ou application qui ne présente plus de frames), `stop()` journalise un avertissement, désactive quand même les hooks et retourne `Err(Error::ShutdownTimeout)` (ou libère l’état CPU sans appeler d’API GL sur le mauvais thread) afin de ne jamais bloquer indéfiniment.
4. **Retrait du detour `wglSwapBuffers`** : `detour.disable()` puis attente que `PRESENT_IN_FLIGHT == 0`.
5. **Drop du callback client** et retour à l’état `Idle`.

> **Important :** le client ne doit appeler `FreeLibrary` qu’après le retour de `stop()`. Un court délai de grâce ou le drain complet des compteurs `*_IN_FLIGHT` garantit qu’aucun thread n’est en cours d’exécution dans le code de `render-bridge`.

---

## Protection FFI (`catch_unwind`)

Les fonctions `wglSwapBuffers` (detour) et `WndProc` sont des frontières `extern "system"` appelées par Windows / le jeu. Un `panic!` Rust qui traverse une frontière FFI est un **Undefined Behavior** qui tue immédiatement le processus hôte.

Règles strictes :
- Tout le corps Rust des deux hooks (`wglSwapBuffers` et `WndProc`) est encadré par `std::panic::catch_unwind(AssertUnwindSafe(...))`.
- En cas de panique dans le callback client ou le rendu :
  - le garde RAII OpenGL **restaure malgré tout l’état OpenGL** lors du déroulement de pile (`Drop`) ;
  - la panique est journalisée via `log::error!` ;
  - le hook poursuit en appelant la fonction d’origine (`wglSwapBuffers` / `CallWindowProcW`) pour ne pas figer ni casser le jeu.
- Un compteur atomique RAII (`InFlightGuard`) décrémente toujours `*_IN_FLIGHT` dans son `Drop`, même en cas de panique.
