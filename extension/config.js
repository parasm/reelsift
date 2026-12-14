// Settings shared by the page script and the background script.
// After editing, reload the extension in about:debugging.
const REELSIFT = {
  // DM conversations to collect from: the number in instagram.com/direct/t/<number>/.
  threadIds: ['114777749911514'],

  // Where the reelsift app listens. Must match `port` in its config.toml.
  endpoint: 'http://127.0.0.1:7878',

  // How often the open conversation is checked for new links, in milliseconds.
  scanEveryMs: 2500,

  // History scan pacing: pause between scroll steps (min, max), in milliseconds.
  stepPauseMs: [350, 700],

  // History scan stops after this many consecutive steps with nothing older loading
  // (each step waits about 1.7 s, so 90 is roughly two and a half minutes of patience).
  giveUpAfterStuckSteps: 90,

  // The same for the saved-posts page, where Instagram can take over a minute
  // to hand over the next batch.
  savedGiveUpAfterStuckSteps: 150,

  // Also collect from the "Saved" page of your profile (instagram.com/<you>/saved/...).
  savedPosts: true,

  // "Capture reel videos": frames read from each reel's player, and their height in pixels.
  captureFrames: 10,
  captureHeight: 960,

  // Pause between reels while capturing (min, max), in milliseconds. A random
  // time in this range is waited after each reel.
  capturePauseMs: [4000, 9000],

  // The pause between reels is never shorter than this, whatever the range above says.
  captureMinGapMs: 1000,
};
