# Backend OpenGL — Windows

## Fonction hookée

- **Module** : `opengl32.dll`
- **Symbole** : `wglSwapBuffers(hdc: HDC) -> BOOL`
- **Outil** : `detour` (`darfink/detour-rs`)

**Pourquoi `wglSwapBuffers` :** sur Windows, LWJGL/GLFW (Minecraft) et la grande majorité des applications OpenGL modernes appellent `wglSwapBuffers` sur le render thread avec un contexte OpenGL déjà courant (`wglGetCurrentContext()` non nul). `gdi32.dll!SwapBuffers` est un point d’entrée GDI indirect qui peut être contourné selon les pilotes ICD.

---

## Déroulé d’un passage dans le hook

À chaque appel de `wglSwapBuffers(hdc)` :

1. Incrémenter `PRESENT_IN_FLIGHT` (garde RAII).
2. Si l’état est `Stopping` → détruire les ressources GL/ImGui sur ce contexte, signaler `stop()`, appeler l’original et retourner.
3. Vérifier qu’un contexte OpenGL valide est actif (`wglGetCurrentContext() != null`) et récupérer le `HWND` (`WindowFromDC(hdc)`). Si indisponible ou taille de zone client nulle (`0x0`, fenêtre minimisée), ignorer le dessin et appeler l’original.
4. Détecter un éventuel **changement de `HGLRC` ou de `HWND`** (ex. passage plein écran / recréation de contexte) : si le contexte a changé, réinitialiser proprement le présentateur OpenGL (et le sous-classage `WndProc` si le `HWND` a changé).
5. **Initialisation paresseuse (lazy)** au premier passage valide :
   - créer le `glow::Context` via `wglGetProcAddress` + `GetProcAddress(opengl32.dll)` ;
   - créer `dear_imgui_rs::Context` et `dear_imgui_glow::AutoRenderer` (ou `Renderer`) ;
   - installer le sous-classage `WndProc` sur le `HWND` (une seule fois).
6. Mettre à jour `ImGuiIO` :
   - `DisplaySize` depuis `GetClientRect(hwnd)` (gère nativement le **redimensionnement** à chaque frame) ;
   - `DeltaTime` depuis `std::time::Instant` (borné, ex. `[1e-5, 0.25]`).
7. Sous `catch_unwind` + garde RAII d’état OpenGL :
   1. exécuter le callback client (`FrameContext` → primitives `Canvas` + éventuel `menu`) ;
   2. produire la `DrawData` ImGui et l’envoyer à `dear-imgui-glow` ;
   3. restaurer l’état OpenGL (garanti par `Drop` du garde RAII, même si le dessin échoue ou panique).
8. Appeler **exactement une fois** le `wglSwapBuffers` d’origine et retourner son résultat.

---

## Sauvegarde et restauration d’état OpenGL (Core Profile)

Minecraft moderne (1.21+) et de nombreux moteurs utilisent **OpenGL 3.2+ Core Profile** : `glPushAttrib` / `glPopAttrib` n’existent pas et génèrent une erreur GL.  
De plus, les renderers ImGui ne restaurent pas systématiquement tous les états critiques d’un moteur de jeu (notamment sRGB ou les samplers OpenGL 3.3).

Un garde RAII (`GlStateGuard`) sauvegarde avant le rendu et restaure dans `Drop` :

- **Pipeline & bindings** : `CURRENT_PROGRAM`, `VERTEX_ARRAY_BINDING`, `ARRAY_BUFFER_BINDING`, `ELEMENT_ARRAY_BUFFER_BINDING`, `DRAW_FRAMEBUFFER_BINDING` / `READ_FRAMEBUFFER_BINDING`.
- **Textures & samplers** : `ACTIVE_TEXTURE`, `TEXTURE_BINDING_2D` (sur l’unité 0 et l’unité active), `SAMPLER_BINDING` (OpenGL 3.3+ : binder `0` pendant le rendu ImGui puis restaurer).
- **Viewport & rasterizer** : `VIEWPORT`, `SCISSOR_BOX`, `POLYGON_MODE` (si supporté), `COLOR_WRITEMASK`.
- **Capabilities (`glIsEnabled` / `glEnable` / `glDisable`)** :
  - `GL_BLEND` (+ `BLEND_SRC_RGB`, `BLEND_DST_RGB`, `BLEND_SRC_ALPHA`, `BLEND_DST_ALPHA`, `BLEND_EQUATION_RGB`, `BLEND_EQUATION_ALPHA`) ;
  - `GL_SCISSOR_TEST`, `GL_DEPTH_TEST`, `GL_CULL_FACE`, `GL_STENCIL_TEST` ;
  - **`GL_FRAMEBUFFER_SRGB`** (à désactiver pendant le rendu ImGui si actif, puis restaurer, afin d’éviter des couleurs délavées) ;
  - `GL_PRIMITIVE_RESTART` (si pertinent).
- **Pixel store** (lors de l’upload initial de l’atlas de police) : `GL_PIXEL_UNPACK_BUFFER_BINDING`, `GL_UNPACK_ROW_LENGTH`, `GL_UNPACK_ALIGNMENT`.

Avant d’appeler ImGui, on force un état connu minimal (framebuffer `0`, sampler `0`, `GL_FRAMEBUFFER_SRGB` désactivé, `COLOR_WRITEMASK` à `true`), puis `Drop` remet l’état exact du jeu.
