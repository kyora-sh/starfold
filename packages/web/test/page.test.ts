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

/** one frame: the callbacks waiting for it, not those they ask for. */
function frame() {
	const due = [...env.frames.values()];
	env.frames.clear();
	for (const cb of due) cb(performance.now());
}

/** another test loads the page too, and a module runs once: the query makes this a copy of its own. */
const PAGE = '../src/client/main?page';

test('the first picture is drawn before audio is opened', async () => {
	await import(PAGE);
	let painted = 0;
	env.window.addEventListener('starfold:firstframe', () => painted++);
	FakeWorker.all[0]!.emit({ t: 'painted' });
	frame();
	await Bun.sleep(5);
	expect([painted, opened]).toEqual([1, 0]);
	frame();
	expect(opened).toBe(0);
	await Bun.sleep(5);
	expect(opened).toBe(1);
});
