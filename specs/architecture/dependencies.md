# Dépendances & organisation Cargo

## Dépendances retenues

| Crate | Rôle | Justification |
| --- | --- | --- |
| `dear-imgui-rs` | Contexte Dear ImGui, `Ui`, `DrawList`, `DrawData` | Bindings Rust modernes et maintenus autour de Dear ImGui. Ré-exporté pour exposer `&mut imgui::Ui` au client sans conflit de version. |
| `dear-imgui-glow` | Backend de rendu OpenGL pour `dear-imgui-rs` | Même train de versions et mêmes types (`DrawData`) que `dear-imgui-rs` et le futur `dear-imgui-ash`. Évite l’incompatibilité de l’ancien `imgui-glow-renderer` (`imgui-rs`). |
| `glow` | Chargement des pointeurs de fonctions OpenGL | Utilisé par `dear-imgui-glow` et par le garde RAII de sauvegarde/restauration d’état OpenGL. |
| `detour` (`darfink/detour-rs`) | Inline hooking de fonctions natives | Activement maintenu (Rust stable, édition 2024), API typée sûre, support des detours chaînés (cohabitation avec d’autres overlays type Discord/OBS). |
| `windows-sys` | Bindings FFI Win32 | Léger, rapide à compiler, features granulaires (`Win32_Foundation`, `Win32_Graphics_Gdi`, `Win32_Graphics_OpenGL`, `Win32_UI_WindowsAndMessaging`, `Win32_UI_Input_KeyboardAndMouse`, `Win32_System_LibraryLoader`). |
| `thiserror` | Définition propre du type `Error` public | Ergonomique, zéro surcharge runtime. |
| `log` | Journalisation interne des erreurs/warnings | Façade standard : n’impose aucun logger au client qui intègre `render-bridge`. |

### Dépendance future (Vulkan — hors phase 1)
- `dear-imgui-ash` + `ash` : ajoutés uniquement lors de l’implémentation du présentateur Vulkan (voir [`backends/vulkan-roadmap.md`](../backends/vulkan-roadmap.md)).

### Dépendances explicitement exclues
- **`mc-bridge`, JNI, GLFW, Minecraft** : interdits dans `render-bridge` (séparation stricte des responsabilités).
- **`wgpu`** : crée son propre device/swapchain, inadapté au dessin dans un contexte GPU appartenant au jeu.
- **`imgui` / `imgui-glow-renderer` (`imgui-rs`)** : incompatibles avec `dear-imgui-ash` ; écartés au profit de l’écosystème unifié `dear-imgui-rs`.

---

## Feature flags Cargo

Pour préparer la cohabitation OpenGL + Vulkan sans alourdir la compilation :

```toml
[features]
default = ["opengl"]
opengl = ["dep:dear-imgui-glow", "dep:glow"]
# Prévu pour la phase Vulkan :
# vulkan = ["dep:dear-imgui-ash", "dep:ash"]
```

## Cible de plateforme

- La crate cible Windows x86_64 (`#[cfg(target_os = "windows")]`).
- L’application de test OpenGL de validation (`REN-7`) vit dans `examples/` (avec ses propres `dev-dependencies` comme `glutin`/`winit` ou Win32 pur, afin de ne jamais polluer les dépendances normales de la crate).
