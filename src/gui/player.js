// Executed in the Twitch player only. Use public player controls and report decoded video.
(() => {
  if (location.origin !== "https://www.twitch.tv" ||
      location.pathname.toLowerCase().replace(/\/$/, "") !== CHANNEL_PATH) return null;
  const find = target => document.querySelector('[data-a-target="' + target + '"]');
  if (find("login-button")) return { login: true };
  const video = document.querySelector(".video-player video") || document.querySelector("video");
  if (!video) return null;
  video.muted = true;
  if (video.paused) video.play().catch(() => {});

  // Twitch renders each level of its settings menu asynchronously.
  if (Date.now() >= (window.vigilNextQualityCheck || 0)) {
    const settings = find("player-settings-button");
    const quality = find("player-settings-menu-item-quality");
    const choices = Array.from(document.querySelectorAll(
      '[data-a-target="player-settings-menu"] [role="menuitemradio"], [data-a-target="tw-radio"] label, .video-player__settings-menu [data-a-target="tw-radio"], [data-a-target="player-settings-menu"] label, .video-player__settings-menu label'
    )).map(label => {
      const match = label.textContent.match(/\b(\d{2,4})p/i);
      return match && { label, height: Number(match[1]) };
    }).filter(Boolean).sort((a,b) => a.height - b.height);
    if (choices.length) {
      choices[0].label.click();
      window.vigilNextQualityCheck = Date.now() + 60000;
    } else if (quality) {
      quality.click();
    } else if (settings) {
      settings.click();
    }
  }
  return { time: video.currentTime, height: video.videoHeight, paused: video.paused };
})()
