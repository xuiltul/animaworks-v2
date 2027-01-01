/* ── Conversations fetched ahead ───────────────
   Once the open conversation is up to date, the other open ones are fetched one at a
   time, so switching to them draws from the device. */

const START_DELAY_MS = 5000;
const FRESH_MS = 10 * 60 * 1000;
const MAX_CONVERSATIONS = 8;

/**
 * @param {object} opts
 * @param {() => Array<{anima: string, threadId: string}>} opts.list - In order of use
 * @param {(anima: string, threadId: string) => Promise<any>} opts.fetchFeed
 * @param {(anima: string, threadId: string) => Promise<number>} opts.keptAt
 * @param {() => boolean} opts.busy - True while the line is needed for something else
 * @returns {() => void} Stop
 */
export function startFeedPrefetch({ list, fetchFeed, keptAt, busy }) {
  let stopped = false;
  const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
  void (async () => {
    await wait(START_DELAY_MS);
    if (navigator.connection?.saveData) return;
    for (const { anima, threadId } of list().slice(0, MAX_CONVERSATIONS)) {
      while (!stopped && (busy() || document.visibilityState === "hidden")) await wait(3000);
      if (stopped) return;
      if (Date.now() - await keptAt(anima, threadId) < FRESH_MS) continue;
      try { await fetchFeed(anima, threadId); } catch { return; } // a bad line: leave it for the next start
      await wait(300);
    }
  })();
  return () => { stopped = true; };
}
