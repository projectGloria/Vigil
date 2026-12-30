(() => {
  const path = location.pathname.toLowerCase().replace(/\/$/, "");
  if (location.origin !== "https://www.twitch.tv" || path !== CHANNEL_PATH) return null;
  if (document.querySelector('[data-a-target="login-button"]')) return {login:true};
  const playback = PLAYER_SCRIPT;
  const chest = document.querySelector(
    '.community-points-summary .claimable-bonus__icon, .community-points-summary .claimable-bonus__icon-container, .community-points-summary [data-test-selector="claimable-bonus__icon"]'
  )?.closest("button");
  const ready = !!document.querySelector(".community-points-summary, [data-test-selector='community-points-summary']");
  const clicked = !!(ACTIVATE && chest && !chest.disabled && chest.getClientRects().length);
  if (clicked) chest.click();
  return {...playback, ready, clicked};
})()
