// Chat and inventory controllers must stay video-free, including previews and redirects.
(() => {
  HTMLMediaElement.prototype.play = () => Promise.resolve();
  document.addEventListener("play", event => event.target.pause?.(), true);
})();
