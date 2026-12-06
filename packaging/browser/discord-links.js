(() => {
  "use strict";

  const discordHosts = new Set([
    "discord.com",
    "discordapp.com",
    "canary.discord.com",
    "ptb.discord.com",
    "canary.discordapp.com",
  ]);

  const isId = (segment) => /^[0-9]{1,20}$/.test(segment);

  // Keep this allowlist aligned with crates/yapfast-discord/src/link.rs.
  function supportedPath(parts) {
    const [kind, id, ...rest] = parts;
    switch (kind) {
      case "channels":
        return (id === "@me" || isId(id)) && rest.length <= 2 && rest.every(isId)
          ? parts.join("/")
          : null;
      case "users":
        return parts.length === 2 && isId(id) ? parts.join("/") : null;
      case "events":
        return (parts.length === 3 || parts.length === 4) && parts.slice(1).every(isId)
          ? parts.join("/")
          : null;
      case "invite":
      case "gifts": {
        if (parts.length !== 2) return null;
        const code = id.replace(/\.$/, "");
        if (!/^[a-zA-Z0-9-]+$/.test(code)) return null;
        if (kind === "invite") return code.length <= 64 ? `invite/${code}` : null;
        const giftCode = code.replaceAll("-", "");
        return giftCode.length >= 8 && giftCode.length <= 32 ? `gifts/${giftCode}` : null;
      }
      default:
        return null;
    }
  }

  function harmonyLink(href) {
    let url;
    try {
      url = new URL(href);
    } catch {
      return null;
    }
    if (url.username || url.password || url.port || !url.pathname.startsWith("/")) return null;

    const parts = url.pathname.slice(1).split("/");
    if (parts.at(-1) === "") parts.pop();
    if (parts.includes("")) return null;

    if (url.protocol === "discord:") {
      if (url.hostname && url.hostname !== "-") parts.unshift(url.hostname);
    } else if (url.protocol === "https:" || url.protocol === "http:") {
      const host = url.hostname.replace(/^www\./, "");
      if (host === "discord.gg" || host === "discord.gift") {
        if (parts.length !== 1) return null;
        parts.unshift(host === "discord.gg" ? "invite" : "gifts");
      } else if (!discordHosts.has(host)) {
        return null;
      }
    } else {
      return null;
    }

    const path = supportedPath(parts);
    return path ? `harmony://-/${path}` : null;
  }

  window.addEventListener("click", (event) => {
    if (!event.isTrusted || !event.cancelable || event.defaultPrevented || event.button !== 0 ||
        event.altKey || event.ctrlKey || event.metaKey || event.shiftKey) return;
    if (!(event.target instanceof Element) || event.target.closest("button, [role='button']")) return;

    const anchor = event.target.closest("a[href]");
    if (!(anchor instanceof HTMLAnchorElement) || anchor.hasAttribute("download")) return;
    const href = anchor.getAttribute("href")?.trim();
    if (!href || href.startsWith("#") || href.startsWith("?")) return;

    const link = harmonyLink(anchor.href);
    if (!link) return;

    // Hand off during the trusted click, before Discord's navigation runs.
    window.location.assign(link);
    event.preventDefault();
    event.stopImmediatePropagation();
  }, { capture: true });
})();
