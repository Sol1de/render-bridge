# Canevas 2D et menu ImGui

## Modèle immédiat par frame

À chaque frame, le canevas repart d’un état vide. Une primitive non redemandée à la frame suivante disparaît automatiquement. `render-bridge` ne conserve aucun état de scène et ne fournit pas de système d’animation intégré : le client calcule ses positions/couleurs d’une frame à l’autre (en utilisant `delta_time()` si besoin).

---

## Système de coordonnées et couleurs

- **Origine `(0.0, 0.0)`** : coin **supérieur gauche** de la zone client de la fenêtre (convention Dear ImGui et standard 2D écran).
- **Axes** : `+X` vers la droite, `+Y` vers le bas.
- **Unité** : pixels de la zone client correspondant exactement à `FrameContext::viewport()`.
- **Couleurs** : type dédié `Color` (RGBA, soit `u8` `[r, g, b, a]` via `Color::rgba8(r, g, b, a)` / `Color::rgba_f32(r, g, b, a)`), converti en interne vers le format attendu par Dear ImGui.

```rust
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}
```

---

## Primitives du canevas (`Canvas`)

Le canevas traduit directement chaque commande sur la `BackgroundDrawList` de Dear ImGui :

| Méthode | Paramètres essentiels | Usage typique |
| --- | --- | --- |
| `line(from, to, color, thickness)` | `[f32; 2]`, `[f32; 2]`, `Color`, `f32` | Tracers, squelettes, séparateurs |
| `rect(min, max, color, thickness)` | `[f32; 2]`, `[f32; 2]`, `Color`, `f32` | Boîtes ESP (contour) |
| `rect_filled(min, max, color)` | `[f32; 2]`, `[f32; 2]`, `Color` | Fonds de HUD, barres de vie |
| `text(pos, color, text)` | `[f32; 2]`, `Color`, `&str` | Noms au-dessus des boîtes, compteurs HUD |

Options simples acceptées si utiles dès le départ ou en évolution mineure :
- Coins arrondis optionnels (`rounding: f32`, défaut `0.0`) sur les rectangles, ou méthode `rect_rounded` / `rect_filled_rounded`.
- Le texte utilise l’atlas de police ImGui chargé par `render-bridge` (support UTF-8 / accents latins par défaut ; taille de police standard ImGui dans un premier temps).

---

## Menu ImGui (`FrameContext::menu`)

- Le client appelle `ctx.menu(|ui| { ... })` **uniquement** quand il souhaite afficher un menu sur la frame courante.
- `ui` est directement `&mut dear_imgui_rs::Ui` : aucune couche de façade maison sur les widgets.
- Un seul appel ou plusieurs fenêtres ImGui dans le bloc `menu` sont possibles dans la même frame.
- **Détection d’ouverture du menu** :
  - Si `ctx.menu(...)` est appelé pendant la frame → état `menu_open = true` pour le routage des entrées.
  - Si `ctx.menu(...)` n’est **pas** appelé pendant la frame → état `menu_open = false` dès la fin de cette frame, et les entrées repartent immédiatement au jeu.

---

## Ordre d’affichage (Z-order)

Dans une même frame, les deux couches partagent la même `DrawData` ImGui :
1. **Primitives du canevas** (modules / HUD / ESP) : dessinées sur la **`BackgroundDrawList`** (dans l’ordre d’appel du client).
2. **Fenêtres du menu** (`ctx.menu(|ui| ...)`) : dessinées par-dessus les primitives par Dear ImGui.

Ce découpage garantit que le menu reste toujours lisible et cliquable même lorsque des visuels couvrent l’écran.
