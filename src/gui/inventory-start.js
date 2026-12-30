// Read inventory responses requested by the platform’s own rewards page.
// Keep display fields only, so the dashboard never receives account or request data.
(() => {
  if (window !== window.top) return;
  if (location.origin === "https://kick.com") {
    // Keep only progress fields from rewards responses fetched by Kick itself.
    const nativeFetch = window.fetch;
    window.fetch = function (...args) {
      const response = nativeFetch.apply(this,args);
      const url = new URL(args[0]?.url || args[0],location.href);
      if (url.origin === location.origin && /\/(?:drops|rewards)(?:\/|$)/.test(url.pathname)) {
        response.then(r=>r.clone().json()).then(payload=>{
          const root = payload?.data ?? payload;
          const items = root?.rewards ?? root?.drops ?? root?.campaigns ?? root;
          if (!Array.isArray(items)) return;
          const rows = [];
          for (const item of items) {
            const drops = item.rewards ?? item.drops ?? [item];
            if (!Array.isArray(drops)) continue;
            for (const drop of drops) {
              const required = drop.required_minutes_watched ?? drop.required_minutes ?? drop.watch_time_minutes;
              const minutes = drop.current_minutes_watched ?? drop.minutes_watched ?? drop.progress?.minutes_watched;
              if (!(Number.isFinite(required) && required>0 && Number.isFinite(minutes) && minutes>=0)) continue;
              const game = item.category?.name || item.game?.name || item.campaign?.name || item.name;
              rows.push({game:game || "Other rewards",name:drop.name || drop.title || "Drop",
                image:drop.image_url || drop.image?.url || drop.image || "", minutes, required,
                claimed:drop.is_claimed===true,percent:Math.min(100,Math.floor(100*minutes/required))});
            }
          }
          if (rows.length) window.vigilRewards=rows;
        }).catch(()=>{});
      }
      return response;
    };
    return;
  }
  if (location.origin !== "https://www.twitch.tv" ||
      location.pathname !== "/drops/inventory") return;

  function readInventory(body) {
    for (const result of Array.isArray(body) ? body : [body]) {
      const campaigns = result?.data?.currentUser?.inventory?.dropCampaignsInProgress;
      if (!Array.isArray(campaigns)) continue;
      const rewards = [];
      for (const campaign of campaigns) {
        const game = campaign?.game?.displayName || campaign?.game?.name || campaign?.name;
        if (!game) continue;
        for (const drop of campaign.timeBasedDrops || []) {
          const required = drop?.requiredMinutesWatched;
          const watched = drop?.self?.currentMinutesWatched;
          if (!Number.isFinite(required) || required <= 0) continue;
          const claimed = drop.self?.isClaimed === true;
          const minutes = claimed ? required : Number.isFinite(watched) ? Math.max(0, watched) : null;
          const percent = minutes === null ? null : Math.min(100, Math.floor(minutes * 100 / required));
          const benefits = (drop.benefitEdges || []).map(edge => edge?.benefit).filter(Boolean);
          for (const benefit of benefits.length ? benefits : [drop]) {
            rewards.push({
              game, name: benefit.name || drop.name || campaign.name,
              image: benefit.imageAssetURL || campaign.game?.boxArtURL || "",
              minutes, required, percent, claimed
            });
          }
        }
      }
      window.vigilRewards = rewards;
    }
  }

  const fetchPage = window.fetch;
  window.fetch = function (...args) {
    const request = args[0];
    const response = fetchPage.apply(this, args);
    if (/^https:\/\/gql\.twitch\.tv\/gql(?:\?|$)/.test(request?.url || request)) {
      response.then(r => r.clone().json()).then(readInventory).catch(() => {});
    }
    return response;
  };
})();
