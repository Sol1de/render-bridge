# API publique & cycle de vie

## Points d’entrée

La crate expose une API minimale et indépendante du backend graphique, plus un ré-export de `dear_imgui_rs` (pour garantir la correspondance de version sur `&mut Ui` côté client).

```rust
pub use dear_imgui_rs as imgui;

/// Installe le hook de présentation et enregistre le callback de rendu.
/// Ne doit jamais être appelé depuis `DllMain`.
pub fn install<F>(callback: F) -> Result<(), Error>
where
    F: FnMut(&mut FrameContext<'_>) + Send + 'static;

/// Demande l'arrêt, libère les ressources GPU sur le thread graphique,
/// retire tous les hooks (présentation + WndProc) et attend la fin des
/// appels en cours afin d'autoriser le déchargement de la DLL.
pub fn stop() -> Result<(), Error>;

/// Indique si le bridge est actuellement installé et actif.
pub fn is_installed() -> bool;
```

### Idempotence et réinstallation
- Appeler `install()` alors que le bridge est déjà installé retourne `Err(Error::AlreadyInstalled)` sans poser de second hook ni dupliquer le callback.
- Appeler `stop()` alors que rien n’est installé est un no-op sûr (`Ok(())`).
- Après un `stop()` réussi, un nouvel appel à `install()` doit fonctionner proprement.

---

## `FrameContext`

Le callback client est exécuté à chaque frame exploitable sur le thread graphique de l’application hôte. Il reçoit un `FrameContext<'_>` éphémère qui porte uniquement ce dont le client a besoin pour dessiner la frame courante :

```rust
pub struct FrameContext<'a> { /* interne */ }

impl<'a> FrameContext<'a> {
    /// Taille courante de la zone client / framebuffer en pixels `(largeur, hauteur)`.
    /// Indispensable côté client pour projeter des coordonnées 3D -> 2D.
    pub fn viewport(&self) -> [f32; 2];

    /// Temps écoulé depuis la frame précédente, en secondes (borné pour éviter
    /// les valeurs nulles ou aberrantes après une pause).
    pub fn delta_time(&self) -> f32;

    /// Événements clavier captés depuis la frame précédente.
    /// Permet au client de gérer librement son raccourci d'ouverture/fermeture de menu.
    pub fn key_events(&self) -> &[KeyEvent];

    /// Accès au canevas 2D de la frame (primitives : lignes, rectangles, texte).
    pub fn canvas(&mut self) -> &mut Canvas<'_>;

    /// Ouvre le bloc menu ImGui pour cette frame et expose directement `&mut imgui::Ui`.
    /// Si cette méthode n'est pas appelée sur la frame, aucun menu n'est considéré ouvert
    /// et les entrées souris/clavier ne sont pas capturées.
    pub fn menu<R>(&mut self, build: impl FnOnce(&mut imgui::Ui) -> R) -> R;
}
```

### Événements touches (`KeyEvent`)
`render-bridge` ne décide pas du raccourci du menu. Il accumule entre deux frames les transitions clavier reçues dans `WndProc` et les livre au client dans `key_events()` (puis vide le tampon à la fin de la frame) :

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyEvent {
    /// Code touche virtuel Windows (ex. VK_INSERT, VK_RSHIFT) ou enum découplé mappé dessus.
    pub key: KeyCode,
    pub pressed: bool,
    pub repeat: bool,
}
```

---

## Erreurs publiques

```rust
#[derive(Debug, thiserror::Error)]
pub enum Error {
    AlreadyInstalled,
    UnsupportedBackend,
    HookInstallFailed(String),
    HookRemoveFailed(String),
    ShutdownTimeout,
    Internal(String),
}
```

- En phase 1 (OpenGL uniquement), si le module `opengl32.dll` ou `wglSwapBuffers` est introuvable dans le processus, `install()` retourne `Err(Error::UnsupportedBackend)`.
- Les erreurs internes de rendu sur une frame donnée ne remontent pas via `install()` : elles sont journalisées via la façade `log` et la frame est ignorée sans bloquer la présentation d’origine.

---

## Contrat de concurrence

- `install()` et `stop()` sont appelables depuis n’importe quel thread du client (hors `DllMain`).
- Le callback client exige `Send + 'static` (pas besoin de `Sync` : il est exécuté exclusivement et séquentiellement sur le render thread, sous garde interne).
- Si le client partage des données métier entre ses propres threads (ex. lecture du jeu) et le callback, il synchronise ses propres structures (`Arc`, `RwLock`, canaux, snapshots atomiques).
- Toute panique dans le callback est interceptée par `render-bridge` (voir [`architecture/lifecycle-and-safety.md`](../architecture/lifecycle-and-safety.md)).
