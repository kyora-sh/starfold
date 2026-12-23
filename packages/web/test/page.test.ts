import { afterAll, beforeAll, expect, test } from 'bun:test';
import { type Env, FakeEl, FakeWorker, install } from './fakedom';

/** an element with the few more things the page's own markup is asked for. */
class PageEl extends FakeEl {
	classList = {
		add() {},
		remove() {},
		toggle: () => false,
		contains: () => false,
	};
	dataset: Record<string, string> = {};
	querySelector() {
		return new PageEl('div');
	}
	querySelectorAll() {
		return [];
	}
}

let env: Env;
let opened = 0;
const g = globalThis as unknown as Record<string, unknown>;
const ADDED = ['location', 'AudioContext', 'AudioDecoder'];
const saved = new Map(ADDED.map((k) => [k, g[k]]));

beforeAll(() => {
	env = install();
	const els = new Map<string, PageEl>();
	env.document.getElementById = (id: string) => {
		if (!els.has(id)) els.set(id, new PageEl('div'));
		return els.get(id);
	};
	env.document.createElement = (tag: string) => new PageEl(tag);
	env.document.body = new PageEl('body');
	env.document.documentElement = new PageEl('html');
	g.location = new URL('http://127.0.0.1:6901/');
	g.AudioDecoder = () => {};
	g.AudioContext = class {
		state = 'suspended';
		audioWorklet = { addModule: () => new Promise(() => {}) };
		constructor() {
			opened++;
		}
		resume() {
			return Promise.resolve();
		}
	};
});

afterAll(() => {
	env.restore();
	for (const [k, v] of saved) g[k] = v;
});

/** a timer the page has cleared. */
const GONE = { run() {}, ms: -1 };

/** one frame: the callbacks waiting for it, not those they ask for. */
function frame() {
	const due = [...env.frames.values()];
	env.frames.clear();
	for (const cb of due) cb(performance.now());
}

/** another test loads the page too, and a module runs once: the query makes this a copy of its own. */
const PAGE = '../src/client/main?page';

/**
 * the page's timers are kept here and run by the test. nothing waits after the import, so the
 * audio timer another test's page left behind cannot fire in between and be counted.
 */
test('the first picture is drawn before audio is opened', async () => {
	const timers = new Map<number, { run: () => void; ms: number }>();
	const real = { setTimeout: g.setTimeout, clearTimeout: g.clearTimeout };
	g.setTimeout = (run: () => void, ms = 0) => {
		timers.set(timers.size + 1, { run, ms });
		return timers.size;
	};
	g.clearTimeout = (id: number) => timers.get(id) && timers.set(id, GONE);
	const due = () => [...timers.values()].filter((t) => t.ms === 0);
	try {
		await import(PAGE);
		let painted = 0;
		env.window.addEventListener('starfold:firstframe', () => painted++);
		opened = 0;
		FakeWorker.all[0]!.emit({ t: 'painted' });
		frame();
		expect([painted, opened, due().length]).toEqual([1, 0, 0]);
		frame();
		expect([opened, due().length]).toEqual([0, 1]);
		due()[0]!.run();
		expect(opened).toBe(1);
		expect([...timers.values()].filter((t) => t.ms === 2000)).toEqual([]);
	} finally {
		Object.assign(g, real);
	}
});

/** loads another copy of the page, with a link to the worker or without: the worker's address. */
async function workerOf(page: string, href?: string) {
	const find = env.document.getElementById as (id: string) => unknown;
	env.document.getElementById = (id: string) =>
		id === 'worker' ? (href ? { href } : null) : find(id);
	await import(page);
	env.document.getElementById = find;
	return String(FakeWorker.all.at(-1)!.url);
}

test("the worker is started under the page's name for it, with the page's query", async () => {
	const real = g.setTimeout;
	g.setTimeout = () => 0;
	g.location = new URL('http://127.0.0.1:6901/?stats&nohwdecode');
	try {
		expect([
			await workerOf('../src/client/main?named', 'http://a/worker.js?v=0a'),
			await workerOf('../src/client/main?plain'),
		]).toEqual([
			'http://a/worker.js?v=0a#?stats&nohwdecode',
			'worker.js#?stats&nohwdecode',
		]);
	} finally {
		g.setTimeout = real;
	}
});
