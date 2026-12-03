# Spécifications techniques — `render-bridge`

`render-bridge` est une crate Rust Windows qui affiche un menu interactif et des visuels 2D (lignes, rectangles, texte) dans les frames d’une application qui présente déjà via une API graphique (OpenGL aujourd’hui, Vulkan à terme).  
Conçue pour être appelée depuis une DLL déjà chargée dans le processus cible (premier cas d’usage : un client Minecraft qui relie séparément `mc-bridge` et `render-bridge`), elle intercepte la présentation, dessine via Dear ImGui, restaure l’état graphique de l’hôte, puis se retire proprement.

## Principes directeurs

1. **Zéro couplage métier / jeu** : `render-bridge` ne dépend **d’aucune manière** de `mc-bridge`, de Minecraft, de JNI ou de GLFW. Elle doit fonctionner dans n’importe quelle application Windows présentant des frames OpenGL (et à terme Vulkan).
2. **API agnostique du backend graphique** : aucun type OpenGL ou Vulkan n’apparaît dans l’API publique. Le passage d’OpenGL à Vulkan ne casse pas le callback du client.
3. **Un seul pipeline de dessin (Dear ImGui)** : `dear-imgui-rs` produit à la fois les widgets du menu et les primitives 2D (lignes, rectangles, texte) dans la même frame.
4. **Sûreté d’injection et de déchargement DLL** : installation explicite (jamais dans `DllMain`), isolation contre les `panic!` aux frontières FFI, restauration stricte de l’état graphique et démontage synchronisé de tous les hooks avant déchargement.

## Sommaire

### API publique
- [`api/public-api.md`](./api/public-api.md) — Cycle de vie (`install` / `stop`), `FrameContext` (viewport, `delta_time`, événements touches), types d’erreur et contraintes de concurrence.
- [`api/canvas-and-menu.md`](./api/canvas-and-menu.md) — Primitives du canevas (coordonnées, couleurs, ligne, rectangle, texte, z-order) et ouverture du menu via `&mut Ui`.

### Architecture & sûreté
- [`architecture/dependencies.md`](./architecture/dependencies.md) — Choix justifiés des dépendances (`dear-imgui-rs`, `dear-imgui-glow`, `detour`, `windows-sys`, `glow`, futur `dear-imgui-ash`) et feature flags Cargo.
- [`architecture/multi-backend.md`](./architecture/multi-backend.md) — Abstraction interne `Presenter` et séparation entre backends OpenGL et Vulkan.
- [`architecture/lifecycle-and-safety.md`](./architecture/lifecycle-and-safety.md) — Machine à états, destruction des ressources GPU sur le render thread, drain avant `FreeLibrary` et protection `catch_unwind`.

### Backends graphiques
- [`backends/opengl-windows.md`](./backends/opengl-windows.md) — Hook `opengl32.dll!wglSwapBuffers`, redimensionnement/DPI, changement de contexte et garde RAII de restauration d’état OpenGL Core Profile.
- [`backends/vulkan-roadmap.md`](./backends/vulkan-roadmap.md) — Contraintes et pistes pour le futur présentateur Vulkan (`dear-imgui-ash`, dynamic rendering, injection).

### Fenêtre & entrées
- [`input/window-and-input.md`](./input/window-and-input.md) — Sous-classage `WndProc` unique, routage ImGui, blocage `WM_INPUT`/souris/clavier, remontée des touches au client, gestion du curseur et retrait propre.
