import { onLinkClick, onLinkMenu } from "$lib/links";

// Na captura: vale para todas as telas e chega antes do script de links do plugin opener, que ignora o que já foi tratado.
document.addEventListener("click", onLinkClick, true);
document.addEventListener("auxclick", onLinkClick, true);
document.addEventListener("contextmenu", onLinkMenu, true);
