# Abstraction interne multi-backend

## Objectif

Isoler tout ce qui dépend d’une API graphique (OpenGL aujourd’hui, Vulkan ensuite) derrière une frontière interne claire, tout en partageant :
- l’API publique (`install`, `stop`, `FrameContext`, `Canvas`) ;
- la gestion du `dear_imgui_rs::Context` et la construction de la `DrawData` ;
- la gestion des entrées fenêtre (`WndProc` Windows) ;
- la machine à états du cycle de vie et la protection `catch_unwind`.

---

## Organisation des modules

```text
src/
├── lib.rs                 # API publique, ré-export `imgui`, orchestration install/stop
├── canvas.rs              # Canvas, Color, traduction commandes -> BackgroundDrawList
├── frame.rs               # FrameContext, viewport, delta_time, KeyEvent
├── state.rs               # Machine à états globale, synchronisation, drain au stop()
├── input/
│   ├── mod.rs             # Tampon KeyEvent, état menu_open, routage ImGui
│   └── win32_wndproc.rs   # Sous-classage SetWindowLongPtrW unique, WM_INPUT, WM_SETCURSOR
└── backend/
    ├── mod.rs             # Trait Presenter + sélection/détection du backend actif
    ├── opengl/
    │   ├── mod.rs         # Cycle de vie du présentateur OpenGL
    │   ├── hook.rs        # Detour sur opengl32.dll!wglSwapBuffers
    │   └── gl_state.rs    # Garde RAII de sauvegarde/restauration d'état OpenGL
    └── vulkan/            # (Futur — REN-9, derrière feature `vulkan`)
```

---

## Trait interne `Presenter`

Chaque backend implémente un contrat interne minimal (non exposé dans l’API publique) :

```rust
pub(crate) trait Presenter {
    /// Prépare/envoie la DrawData Dear ImGui dans la cible graphique courante
    /// en garantissant la restauration de l'état graphique de l'hôte.
    fn render(&mut self, draw_data: &dear_imgui_rs::DrawData) -> Result<(), String>;

    /// Libère explicitement les ressources GPU du backend.
    /// Doit être appelé sur le thread / contexte graphique valide.
    fn destroy(&mut self);
}
```

### Ce qui reste dans le cœur commun (partagé OpenGL & Vulkan)
1. Mise à jour de `ImGuiIO` (`DisplaySize`, `DeltaTime`, entrées collectées).
2. `imgui_ctx.new_frame()`.
3. Appel du callback client (remplissage `Canvas` + éventuel `menu(&mut ui)`).
4. Mise à jour du flag `menu_open` + états `WantCaptureMouse` / `WantCaptureKeyboard` pour `WndProc`.
5. `imgui_ctx.render()` → obtention de `&DrawData`.
6. Délégation du rendu GPU à `presenter.render(draw_data)`.

### Détection du backend à l’installation
- En phase 1 (`feature = "opengl"` uniquement) : `install()` résout `opengl32.dll!wglSwapBuffers`. S’il est absent du processus, `install()` retourne `Err(Error::UnsupportedBackend)`.
- Quand Vulkan sera ajouté, `backend::select()` choisira le présentateur actif selon les modules/API graphiques détectés dans le processus, sans changement de signature publique.
