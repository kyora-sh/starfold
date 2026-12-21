// Loaded before worker.ts: timers never fire, so whatever waits on one waits forever.
globalThis.setTimeout = (() => 0) as unknown as typeof setTimeout;
