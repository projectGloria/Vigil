(() => {
  const kick = location.origin === "https://kick.com";
  if (kick ? !["/drops/inventory", "/drops/rewards"].includes(location.pathname)
           : location.origin !== "https://www.twitch.tv" || location.pathname !== "/drops/inventory") return null;
  if (kick && document.querySelector('a[href="/login"], [data-testid="login-button"]')) return "Sign in again through Vigil";
  if (document.querySelector('[data-a-target="login-button"]')) return "Sign in again through Vigil";
  const target = typeof vigilTarget === "undefined" ? null : vigilTarget;
  const rewards = window.vigilRewards;

  // Fall back to rendered rewards if the page loads inventory another way.
  const area = document.querySelector('main, [role="main"]');
  if (!area?.innerText.trim()) {
    if (target || rewards?.some(r => r.percent === 100 && !r.claimed)) return null;
    return rewards || null;
  }
  const controls = [...area.querySelectorAll("button")].filter(button =>
    button.tagName === "BUTTON" && !button.disabled && button.getAttribute("aria-disabled") !== "true" &&
    (button.matches('[data-test-selector="DropsCampaignInProgressRewardPresentation-claim-button"]') ||
     /^claim(?: now| drop| reward)?$/i.test(button.innerText.trim())) && button.getClientRects().length);

  // A full meter can persist after a successful claim. Use the same live
  // control check for displaying the action and for submitting it.
  function claimButton(reward) {
    if (reward.claimed || reward.percent !== 100 || !reward.name) return null;
    const matches = controls.filter(button => {
      for (let node = button.parentElement; node && node !== area; node = node.parentElement) {
        if (node.querySelectorAll("img").length > 1 ||
            controls.some(other => other !== button && node.contains(other))) break;
        const image = node.querySelector("img");
        if ((reward.name !== "Drop" && node.innerText.split("\n").some(line => line.trim() === reward.name)) ||
            (reward.image && (image?.currentSrc || image?.src) === reward.image)) return true;
        if (node.matches('.claimable-benefit,[data-testid="drop-card"],article')) break;
      }
      return false;
    });
    return matches.length === 1 ? matches[0] : null;
  }

  function inventory(rows) {
    const buttons = rows.map(claimButton);
    const available = rows.map((r, i) => {
      if (r.percent !== 100) return r;
      const button = buttons[i];
      return {...r, claimable: !!button && buttons.filter(b => b === button).length === 1};
    });
    if (!target) return available;
    if (target.claimed || target.percent !== 100 || window.vigilDropSubmitted) return null;
    const matches = available.filter(r => r.name === target.name && r.game === target.game);
    if (matches.length !== 1) return null;
    const reward = matches[0];
    if (reward.claimed || reward.percent !== 100) return available;
    if (!reward.claimable) return null;
    window.vigilDropSubmitted = true;
    buttons[available.indexOf(reward)].click();
    return true;
  }
  if (rewards?.length) return inventory(rewards);
  const rows = [];
  const duration = text => {
    // Prefer exact elapsed minutes. Twitch also renders "88% of 1 hour"
    // or "14% of 6 hours", where only the required duration is exact.
    const pair = text.match(/(\d+)\s*(?:min(?:utes?)?)?\s*(?:\/|of)\s*(\d+)\s*(?:m\b|min)/i);
    if (pair && Number(pair[2]) > 0) return {minutes:Number(pair[1]), required:Number(pair[2])};
    const total = text.match(/%\s*of\s*(?:(\d+(?:\.\d+)?)\s*(?:hours?|hrs?|h)\b)?(?:\s*(?:and\s*)?(\d+)\s*(?:minutes?|mins?|m)\b)?/i);
    const required = Number(total?.[1] || 0) * 60 + Number(total?.[2] || 0);
    return required > 0 ? {required} : {};
  };
  function rewardTitle(card, picture, meter) {
    const title = text => {
      const value = text?.trim();
      if (!value || /^(?:reward image icon|claim(?: now| drop| reward)?|claimed|ready to claim)$/i.test(value) ||
          /\d\s*%/.test(value) || duration(value).required) return null;
      return value;
    };
    // Twitch puts the name in a separate paragraph beside the progress block.
    // Stop at the first shared container so a missing title cannot borrow a neighbor’s.
    for (let node = card; node && node !== area; node = node.parentElement) {
      if (node.querySelectorAll("img").length > 1 ||
          node.querySelectorAll('[role="progressbar"],progress').length > 1) break;
      const explicit = title(node.querySelector("[data-reward-name]")?.innerText);
      if (explicit) return explicit;
      if (picture && node.contains(picture)) {
        for (const label of node.querySelectorAll("p")) {
          const name = title(label.innerText);
          if (name) return name;
        }
        break;
      }
    }
    return title(picture?.alt) || title(meter.getAttribute("aria-label"));
  }
  const seen = new Set();
  for (const bar of area.querySelectorAll('[role="progressbar"],progress,.inventory-progress-bar,.tw-progress-bar')) {
    const card = bar.closest('.claimable-benefit__content,[data-testid="drop-card"],article,.inventory-progress-bar') || bar.parentElement;
    if (!card || seen.has(card)) continue;
    const meter = card.querySelector('[role="progressbar"],progress') || bar;
    const raw = meter.getAttribute("aria-valuenow") ?? meter.getAttribute("value");
    const max = Number(meter.getAttribute("aria-valuemax") || meter.getAttribute("max") || (meter.tagName === "PROGRESS" ? 1 : 100));
    const timing = duration(card.innerText);
    let percent = raw == null ? Number(card.innerText.match(/\b(100|\d{1,2})\s*%/)?.[1])
                                : Math.floor(Number(raw) * 100 / max);
    if (!Number.isFinite(percent) && Number.isFinite(timing.minutes)) percent = Math.min(100, Math.floor(100 * timing.minutes / timing.required));
    if (!(percent >= 0 && percent <= 100)) continue;
    seen.add(card);
    let game, picture, claimed = false;
    for (let node = card; node && node !== area; node = node.parentElement) {
      const link = node.querySelector('a[href*="/category/"],a[href*="/directory/category/"],a[href*="/directory/game/"]');
      if (!picture && node.querySelectorAll('[role="progressbar"],progress').length <= 1) {
        picture = node.querySelector("img");
        if (node.querySelectorAll("img").length <= 1 &&
            /^(?:already )?claimed[.!]?$/im.test(node.innerText || "")) claimed = true;
      }
      game = link?.title || link?.querySelector("img")?.alt || link?.innerText?.trim()
          || node.querySelector('[data-test-selector="DropsCampaignInProgressDescription"] h3, h4, h3, h2')?.innerText?.trim();
      if (game) break;
    }
    const name = rewardTitle(card, picture, meter) || "Drop";
    rows.push({...timing, game:game || "Other rewards", name,
      image:picture?.currentSrc || picture?.src || "", percent, claimed});
  }
  // A ready tile may replace its progress meter with a button.
  for (const button of controls) {
    for (let node = button.parentElement; node && node !== area; node = node.parentElement) {
      if (node.querySelectorAll("img").length > 1 ||
          controls.some(other => other !== button && node.contains(other))) break;
      const picture = node.querySelector("img");
      if (!picture) continue;
      const name = rewardTitle(node, picture, button);
      const image = picture.currentSrc || picture.src || "";
      if (name && !rows.some(r => r.name === name && r.image === image)) {
        rows.push({game:"Other rewards", name, image, percent:100});
      }
      break;
    }
  }
  // Some layouts render only localized text and no progress element.
  if (!rows.length) {
    for (const line of area.innerText.split("\n")) {
      const match = line.match(/\b(100|\d{1,2})\s*%/);
      if (match) rows.push({...duration(line),game: "Other rewards", name: "Drop", percent: Number(match[1])});
    }
  }
  // A loading shell must not erase a good cached inventory.
  if (rows.length) return inventory(rows);
  if (window.vigilRewards || /no (?:active )?(?:drops|rewards)|inventory is empty/i.test(area.innerText)) return [];
  return null;
})()
