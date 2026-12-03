# Feuille de route — Présentateur Vulkan (`REN-9`)

> **Statut :** différé / optionnel. À démarrer uniquement lorsqu’une session cible (ex. Minecraft 26.2+ / 26.4 en mode Vulkan) est disponible pour tester sur le terrain.

## Stack envisagée

- `dear-imgui-rs` (déjà utilisé par le backend OpenGL — même `Context`, même `DrawData`, même callback client).
- `dear-imgui-ash` (du même train de versions que `dear-imgui-rs`), configuré pour le **Vulkan 1.2 Dynamic Rendering** (`VK_KHR_dynamic_rendering` / core 1.3), aligné avec les prérequis annoncés par Minecraft Vulkan.
- `ash` pour les appels Vulkan bas niveau.

## Contraintes spécifiques à anticiper avant implémentation

Contrairement à OpenGL où `wglSwapBuffers` + `wglGetCurrentContext()` suffisent pour dessiner à chaud dans un processus déjà démarré, Vulkan ne possède pas de contexte implicite par thread :

1. **Objets requis par `dear-imgui-ash`** : `VkInstance`, `VkPhysicalDevice`, `VkDevice`, la `VkQueue` graphique + son `queueFamilyIndex`, la `VkSwapchainKHR`, ses `VkImage` / `VkImageView` et son `VkFormat`.
2. **Impact sur le hooking** : intercepter uniquement `vkQueuePresentKHR` après le démarrage du jeu ne fournit pas directement tous ces objets. Lors de `REN-9`, il faudra évaluer et trancher entre :
   - chargement précoce / interception des créations (`vkCreateDevice`, `vkCreateSwapchainKHR`, `vkGetDeviceQueue`) ;
   - ou mécanisme dédié compatible avec l’injection tardive selon la façon dont la session cible expose Vulkan.
3. **Gestion du redimensionnement (`VK_ERROR_OUT_OF_DATE_KHR` / recréation swapchain)** : les `VkImageView` et pipelines dynamiques dépendant du format/extent devront être recréés lors d’un `vkCreateSwapchainKHR` ultérieur.
4. **Synchronisation à l’arrêt (`stop()`)** : attendre l’inactivité GPU (`vkDeviceWaitIdle` ou fences dédiées) avant de libérer les buffers/pipelines `dear-imgui-ash` et de décharger la DLL.

Ces détails seront affinés directement dans ce document lorsque `REN-9` sera activé.
