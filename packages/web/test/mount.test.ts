import { afterEach, beforeEach, describe, expect, test } from 'bun:test';
import { mount } from '../src/embed/index';
import type { MountOptions, Viewport } from '../src/embed/index';
import { PageLife } from '../src/embed/attempts';
import { STRIPE } from '../src/embed/styles';
import { UNMOUNTED, WORKER_FAILED } from '../src/embed/types';
import type { LifeDown } from '../src/life';
import {
	FakeEl,
	FakeGenerator,
	FakeResizeObserver,
	FakeWorker,
	container,
	install,
} from './fakedom';
import type { Env } from './fakedom';
import { sleep, until } from './server';

let env: Env;
beforeEach(() => {
	env = install();
});
afterEach(() => env.restore());

/** Whether the test is inside one of the client's own calls (mount/connect/unmount). */
let inside = false;
function guarded<T>(f: () => T): T {
	inside = true;
	try {
		return f();
	} finally {
		inside = false;
	}
}

/** Options whose callbacks record what ran, and whether it ran inside a client call. */
function recording(extra: Partial<MountOptions> = {}) {
	const calls: { what: string; inside: boolean }[] = [];
	const o: MountOptions = {
		connect: { url: 'wss://example.test/ws', preamble: () => 'ticket' },
		onStatus: (s) => calls.push({ what: `status:${s}`, inside }),
		onClose: (c, r) => calls.push({ what: `close:${c}:${r}`, inside }),
		...extra,
	};
	return { o, calls };
}

/** The worker's side of the lifecycle port: what the page posted, and a way to answer. */
function workerSide(w: FakeWorker) {
	const got: LifeDown[] = [];
	const port = w.life!;
	port.addEventListener('message', (e: MessageEvent<LifeDown>) =>
		got.push(e.data)
	);
	port.start();
	return { got, port };
}

const tick = () => sleep(0);
const measure = () => FakeResizeObserver.all.at(-1)!.fire();

/** The input commands the page posted to the worker. */
const sends = (w: FakeWorker) =>
	w.posted
		.filter((m) => m.t === 'send')
		.map((m) => (m as unknown as { d: string }).d);

/** A Worker constructor that throws, as a cross-origin script URL makes it. */
function crossOriginWorker(): never {
	throw new DOMException('cross-origin', 'SecurityError');
}

async function opened(w: FakeWorker) {
	const side = workerSide(w);
	await until(() => side.got.some((m) => m.t === 'connect'));
	side.port.postMessage({ t: 'preamble', id: 1 }, []);
	await until(() => side.got.some((m) => m.t === 'preamble'));
	side.port.postMessage({ t: 'open', id: 1 }, []);
	return side;
}

describe('callbacks run only from the queued dispatcher', () => {
	test('none runs inside mount, connect or unmount', async () => {
		const { o, calls } = recording();
		const h = guarded(() => mount(container() as never, o));
		const w = FakeWorker.all[0];
		await opened(w);
		await until(() => calls.some((c) => c.what === 'status:open'));
		guarded(() => h.connect());
		guarded(() => h.unmount());
		await tick();
		expect(calls.map((c) => c.what)).toEqual([
			'status:connecting',
			'status:open',
			`close:${UNMOUNTED.code}:${UNMOUNTED.reason}`,
		]);
		expect(calls.filter((c) => c.inside)).toEqual([]);
	});

	test('a throwing callback is reported and changes nothing; mount still returns its handle', async () => {
		const { o, calls } = recording({
			onStatus: (s) => {
				calls.push({ what: `status:${s}`, inside });
				throw new Error(`host bug on ${s}`);
			},
		});
		const h = mount(container() as never, o);
		expect(typeof h.unmount).toBe('function');
		await opened(FakeWorker.all[0]);
		await until(() => calls.some((c) => c.what === 'status:open'));
		expect(env.reported.map((e) => (e as Error).message)).toEqual([
			'host bug on connecting',
			'host bug on open',
		]);
		h.unmount();
		await tick();
		expect(calls.at(-1)!.what).toBe(
			`close:${UNMOUNTED.code}:${UNMOUNTED.reason}`
		);
	});
});

describe('the container in device pixels', () => {
	const hello = { t: 'hello', w: 1280, h: 720, resize: { scale: 1.5 } };

	test('resize needs both opt-ins and ignores later hellos for the same size', async () => {
		const { o } = recording({ resize: 'device' });
		const box = container(801, 450);
		env.window.devicePixelRatio = 1.25;
		const h = mount(box as never, o);
		const w = FakeWorker.all[0];
		w.emit({ ...hello, resize: undefined });
		expect(sends(w)).toEqual([]);
		w.emit(hello);
		w.emit({ ...hello, w: 1000 });
		expect(sends(w)).toEqual(['sz,1001,562']);
		box.clientHeight = 0;
		measure();
		await sleep(300);
		expect(sends(w)).toHaveLength(1);
		box.clientHeight = 600;
		measure();
		await sleep(150);
		box.clientWidth = 900;
		measure();
		await sleep(150);
		expect(sends(w)).toHaveLength(1);
		await sleep(150);
		expect(sends(w)).toEqual(['sz,1001,562', 'sz,1125,750']);
		h.unmount();
	});

	test('onViewport works without resizing and reports only settled changes', async () => {
		const seen: Viewport[] = [];
		const { o } = recording({
			onViewport(v) {
				seen.push(v);
				if (seen.length === 1) throw new Error('viewport');
			},
		});
		const box = container(800, 450);
		const h = mount(box as never, o);
		expect(seen).toEqual([]);
		const w = FakeWorker.all[0];
		w.emit(hello);
		measure();
		expect(seen).toEqual([]);
		await sleep(100);
		expect(seen).toEqual([]);
		await sleep(200);
		expect(seen).toEqual([{ width: 800, height: 450, devicePixelRatio: 1 }]);
		expect(env.reported).toEqual([new Error('viewport')]);
		box.clientWidth = 500;
		measure();
		await sleep(150);
		box.clientWidth = 400;
		box.clientHeight = 225;
		env.window.devicePixelRatio = 2;
		env.media.at(-1)!.dispatchEvent(new Event('change'));
		await sleep(150);
		expect(seen).toHaveLength(1);
		await sleep(150);
		expect(seen[1]).toEqual({ width: 800, height: 450, devicePixelRatio: 2 });
		measure();
		await sleep(300);
		expect(seen).toHaveLength(2);
		expect(sends(w)).toEqual([]);
		h.unmount();
	});

	test('zero size and unmount suppress sends and queued or pending callbacks', async () => {
		const seen: Viewport[] = [];
		const { o } = recording({
			resize: 'device',
			onViewport: (v) => seen.push(v),
		});
		mount(container() as never, o).unmount();
		const box = container(0, 400);
		const h = mount(box as never, o);
		const w = FakeWorker.all.at(-1)!;
		w.emit(hello);
		await tick();
		expect(seen).toEqual([]);
		expect(sends(w)).toEqual([]);
		box.clientWidth = 600;
		measure();
		await sleep(300);
		expect(seen).toEqual([{ width: 600, height: 400, devicePixelRatio: 1 }]);
		expect(sends(w)).toEqual(['sz,600,400']);
		box.clientWidth = 700;
		measure();
		h.unmount();
		await sleep(300);
		expect(seen).toHaveLength(1);
		expect(w.late).toEqual([]);
	});
});

describe('unmount ends everything at once', () => {
	test('the worker is terminated before unmount returns; afterwards only the unmounted close arrives', async () => {
		let asked = 0;
		const { o, calls } = recording({
			connect: {
				url: 'wss://example.test/ws',
				preamble: () => {
					asked++;
					return 'ticket';
				},
			},
		});
		const h = mount(container() as never, o);
		const w = FakeWorker.all[0];
		const side = await opened(w);
		await until(() => calls.some((c) => c.what === 'status:open'));
		const before = calls.length;
		side.port.postMessage(
			{ t: 'closed', id: 1, code: 4401, reason: 'late' },
			[]
		);
		h.unmount();
		expect(w.terminated).toBe(true);
		await sleep(50);
		side.port.postMessage({ t: 'preamble', id: 1 }, []);
		w.emit({ t: 'hello', w: 1280, h: 720 });
		h.connect();
		await sleep(50);
		expect(calls.slice(before).map((c) => c.what)).toEqual([
			`close:${UNMOUNTED.code}:${UNMOUNTED.reason}`,
		]);
		expect(asked).toBe(1);
		expect(side.got.filter((m) => m.t === 'connect').length).toBe(1);
	});

	test('an unmount while the preamble is pending reports nothing at all', async () => {
		const { o, calls } = recording({
			connect: { url: 'wss://x/ws', preamble: () => new Promise(() => {}) },
		});
		const h = mount(container() as never, o);
		const side = workerSide(FakeWorker.all[0]);
		await until(() => side.got.length === 1);
		side.port.postMessage({ t: 'preamble', id: 1 }, []);
		await tick();
		h.unmount();
		await sleep(50);
		expect(calls.map((c) => c.what)).toEqual(['status:connecting']);
	});

	test('everything mount set up is undone', async () => {
		const { o } = recording();
		const box = container();
		const h = mount(box as never, o);
		const w = FakeWorker.all[0];
		await opened(w);
		w.emit({
			t: 'hello',
			w: 1280,
			h: 720,
			stripes: [
				[0, 368],
				[368, 352],
			],
		});
		w.emit({
			t: 'frames',
			parts: [0, 1].map((i) => ({ i, frame: { close() {} } })),
		});
		const surface = box.children[0];
		expect(FakeGenerator.all.length).toBe(2);
		// A wheel turn queues a scroll frame; a touch starts the long-press timer.
		surface.dispatchEvent(
			Object.assign(new Event('wheel', { cancelable: true }), {
				deltaX: 0,
				deltaY: 40,
				deltaMode: 0,
				clientX: 1,
				clientY: 1,
			})
		);
		surface.dispatchEvent(
			Object.assign(new Event('pointerdown', { cancelable: true }), {
				pointerType: 'touch',
				pointerId: 1,
				clientX: 5,
				clientY: 5,
				button: 0,
			})
		);
		expect(env.frames.size).toBeGreaterThan(0);
		expect(env.window.active.size).toBeGreaterThan(0);
		expect(env.document.active.size).toBeGreaterThan(0);
		const closedBefore = env.portsClosed;

		h.unmount();

		expect(w.terminated).toBe(true);
		expect(w.active.size).toBe(0);
		expect(env.window.active.size).toBe(0);
		expect(env.document.active.size).toBe(0);
		expect(env.frames.size).toBe(0);
		expect(FakeResizeObserver.all.every((r) => r.disconnected)).toBe(true);
		expect(FakeGenerator.all.every((g) => g.stopped)).toBe(true);
		expect(box.children).toEqual([]);
		expect(env.portsClosed).toBeGreaterThan(closedBefore);
		await sleep(700);
		expect(env.vibrated).toBe(0);
	});

	test('the removed elements keep no listener: a touch on a kept surface starts no long press', async () => {
		const { o } = recording();
		const box = container();
		const h = mount(box as never, o);
		const w = FakeWorker.all[0];
		await opened(w);
		const [surface, kbd] = box.children;

		h.unmount();

		expect(surface.active.size).toBe(0);
		expect(kbd.active.size).toBe(0);
		surface.dispatchEvent(
			Object.assign(new Event('pointerdown', { cancelable: true }), {
				pointerType: 'touch',
				pointerId: 1,
				clientX: 5,
				clientY: 5,
				button: 0,
			})
		);
		await sleep(700);
		expect(env.vibrated).toBe(0);
		expect(w.late).toEqual([]);
	});

	test('an image paste whose bytes arrive after unmount posts nothing', async () => {
		const { o } = recording();
		const box = container();
		const h = mount(box as never, o);
		const w = FakeWorker.all[0];
		await opened(w);
		const kbd = box.children[1];
		let bytes: ((b: ArrayBuffer) => void) | undefined;
		const file = {
			type: 'image/png',
			arrayBuffer: () => new Promise<ArrayBuffer>((r) => (bytes = r)),
		};
		kbd.dispatchEvent(
			Object.assign(new Event('paste', { cancelable: true }), {
				clipboardData: {
					getData: () => '',
					items: [{ kind: 'file', type: 'image/png', getAsFile: () => file }],
				},
			})
		);

		expect(bytes).toBeDefined();
		h.unmount();
		bytes?.(new Uint8Array([1, 2, 3]).buffer);
		await sleep(50);

		expect(w.late).toEqual([]);
	});
});

/** A mounted, open embed and a way to drive its keyboard field's paste input. */
async function pasteMount() {
	const box = container();
	const platform = Object.getOwnPropertyDescriptor(navigator, 'platform');
	Object.defineProperty(navigator, 'platform', {
		configurable: true,
		value: 'Linux',
	});
	let h: ReturnType<typeof mount>;
	try {
		h = mount(box as never, recording().o);
	} finally {
		if (platform) Object.defineProperty(navigator, 'platform', platform);
		else Reflect.deleteProperty(navigator, 'platform');
	}
	const w = FakeWorker.all[0];
	await opened(w);
	const kbd = box.children[1];
	const key = (type: string, code: string, k: string, repeat = false) =>
		kbd.dispatchEvent(
			Object.assign(new Event(type, { cancelable: true }), {
				code,
				key: k,
				ctrlKey: true,
				getModifierState: () => false,
				repeat,
			})
		);
	const paste = (getData: () => string, items: unknown[]) =>
		kbd.dispatchEvent(
			Object.assign(new Event('paste', { cancelable: true }), {
				clipboardData: { getData, items },
			})
		);
	const rig = {
		key,
		ctrlV: () => key('keydown', 'KeyV', 'v'),
		blur: () => kbd.dispatchEvent(new Event('blur')),
		pasteText: (text: string) => paste(() => text, []),
		/** An image paste whose conversion ends when the test says so. */
		pasteImage() {
			let done!: (b: ArrayBuffer) => void;
			let fail!: (err: Error) => void;
			const file = {
				type: 'image/png',
				arrayBuffer: () =>
					new Promise<ArrayBuffer>((resolve, reject) => {
						done = resolve;
						fail = reject;
					}),
			};
			paste(
				() => '',
				[{ kind: 'file', type: 'image/png', getAsFile: () => file }]
			);
			return {
				resolve: (b: number) => done(new Uint8Array([b]).buffer),
				reject: () => fail(new Error('unreadable')),
			};
		},
		/** Uploaded images, clipboard text, and V and left Control key events, in the order posted. */
		sent: () =>
			(w.posted as unknown as { t: string; d: string | ArrayBuffer }[]).flatMap(
				({ t, d }) => {
					if (t === 'sendBin')
						return [`img:${new Uint8Array(d as ArrayBuffer).slice(1).join()}`];
					if (t === 'send' && /^(k,118,|k,65507,|c,)/.test(d as string))
						return [d as string];
					return [];
				}
			),
	};
	return { box, w, h, rig };
}

describe('mount', () => {
	test('a worker that fails to load ends the attempt with connect-failed', async () => {
		const { o, calls } = recording();
		mount(container() as never, o);
		const w = FakeWorker.all[0];
		await tick();
		w.dispatchEvent(new Event('error', { cancelable: true }));
		await tick();
		expect(calls.map((c) => c.what)).toEqual([
			'status:connecting',
			'status:connect-failed',
		]);
	});

	test('a worker error while streaming stops the worker and reports one WORKER_FAILED close', async () => {
		const { o, calls } = recording();
		const h = mount(container() as never, o);
		const w = FakeWorker.all[0];
		const side = await opened(w);
		await until(() => calls.some((c) => c.what === 'status:open'));
		w.dispatchEvent(new Event('error', { cancelable: true }));
		await tick();
		expect(w.terminated).toBe(true);
		side.port.postMessage({ t: 'closed', id: 1, code: 1006, reason: '' }, []);
		await tick();
		h.unmount();
		await tick();
		expect(calls.map((c) => c.what)).toEqual([
			'status:connecting',
			'status:open',
			`close:${WORKER_FAILED.code}:${WORKER_FAILED.reason}`,
			'status:closed',
		]);
	});

	test('a top-level page keeps its focus at mount; a pointer on the surface takes it', async () => {
		const box = container();
		const h = mount(box as never, recording().o);
		const [surface, kbd] = box.children;
		expect(kbd.focused).toBe(0);
		surface.dispatchEvent(
			Object.assign(new Event('pointerdown', { cancelable: true }), {
				pointerType: 'mouse',
				pointerId: 1,
				button: 0,
				clientX: 1,
				clientY: 1,
			})
		);
		expect(kbd.focused).toBe(1);
		h.unmount();
		await tick();
	});

	test('keys held when focus leaves the keyboard field are released', async () => {
		const box = container();
		const h = mount(box as never, recording().o);
		const w = FakeWorker.all[0];
		await opened(w);
		const kbd = box.children[1];
		kbd.dispatchEvent(
			Object.assign(new Event('keydown', { cancelable: true }), {
				code: 'KeyA',
				key: 'a',
			})
		);
		const before = sends(w).length;
		kbd.dispatchEvent(new Event('blur'));
		expect(sends(w).slice(before)).toEqual(['k,97,0']);
		h.unmount();
		await tick();
	});

	test('a paste shortcut still pending when focus leaves the keyboard field is dropped', async () => {
		const box = container();
		const h = mount(box as never, recording().o);
		const w = FakeWorker.all[0];
		await opened(w);
		const kbd = box.children[1];
		const key = (type: string, code: string, k: string) =>
			kbd.dispatchEvent(
				Object.assign(new Event(type, { cancelable: true }), {
					code,
					key: k,
					ctrlKey: true,
					metaKey: true,
					getModifierState: () => false,
				})
			);
		key('keydown', 'ControlLeft', 'Control');
		key('keydown', 'MetaLeft', 'Meta');
		key('keydown', 'KeyV', 'v');
		kbd.dispatchEvent(new Event('blur'));
		await sleep(300);
		expect(sends(w).filter((s) => s.startsWith('k,118,'))).toEqual([]);
		h.unmount();
		await tick();
	});

	test('an image paste dropped by a blur sends nothing, and the next paste sends only its own image first', async () => {
		const { h, rig } = await pasteMount();
		rig.ctrlV();
		const first = rig.pasteImage();
		rig.blur();
		first.resolve(1);
		await sleep(20);
		expect(rig.sent()).toEqual([]);
		rig.ctrlV();
		const second = rig.pasteImage();
		second.resolve(2);
		await sleep(20);
		expect(rig.sent()).toEqual(['img:2', 'k,118,1']);
		h.unmount();
		await tick();
	});
	test("a replaced paste shortcut's 150 ms timer does not fire a later paste early", async () => {
		const { h, rig } = await pasteMount();
		rig.ctrlV();
		rig.ctrlV();
		rig.blur();
		rig.ctrlV();
		const last = rig.pasteImage();
		await sleep(250);
		expect(rig.sent()).toEqual([]);
		last.resolve(3);
		await sleep(20);
		expect(rig.sent()).toEqual(['img:3', 'k,118,1']);
		h.unmount();
		await tick();
	});

	test("a replaced image paste's 3 s timer does not fire a later paste early", async () => {
		const { h, rig } = await pasteMount();
		rig.ctrlV();
		const first = rig.pasteImage();
		rig.ctrlV();
		rig.blur();
		await sleep(1500);
		rig.ctrlV();
		const last = rig.pasteImage();
		await sleep(1750);
		expect(rig.sent()).toEqual([]);
		last.resolve(3);
		first.resolve(1);
		await sleep(20);
		expect(rig.sent()).toEqual(['img:3', 'k,118,1']);
		h.unmount();
		await tick();
	}, 10000);
	test('a paste shortcut released while its image converts is sent after the image, with its modifier', async () => {
		const { h, rig } = await pasteMount();
		rig.key('keydown', 'ControlLeft', 'Control');
		rig.ctrlV();
		const img = rig.pasteImage();
		rig.key('keydown', 'KeyV', 'v', true);
		rig.key('keyup', 'KeyV', 'v');
		rig.key('keyup', 'ControlLeft', 'Control');
		await sleep(200);
		expect(rig.sent()).toEqual(['k,65507,1', 'k,65507,0']);
		img.resolve(1);
		await sleep(20);
		expect(rig.sent()).toEqual([
			'k,65507,1',
			'k,65507,0',
			'img:1',
			'k,65507,1',
			'k,118,1',
			'k,118,0',
			'k,65507,0',
		]);
		h.unmount();
		await tick();
	});
	test('an image still converting when a newer paste arrives is never sent', async () => {
		const { h, rig } = await pasteMount();
		rig.ctrlV();
		const stale = rig.pasteImage();
		rig.pasteText('newer');
		stale.resolve(1);
		await sleep(20);
		expect(rig.sent()).toEqual(['c,newer', 'k,118,1']);
		h.unmount();
		await tick();
	});

	test('a paste shortcut whose image fails to convert is not sent, not even by its 3 s timer', async () => {
		const { h, rig } = await pasteMount();
		rig.ctrlV();
		const img = rig.pasteImage();
		img.reject();
		await sleep(3200);
		expect(rig.sent()).toEqual([]);
		h.unmount();
		await tick();
	}, 10000);
	test('an unmount in the same task as a worker error still reports one close', async () => {
		const { o, calls } = recording();
		const h = mount(container() as never, o);
		const w = FakeWorker.all[0];
		await opened(w);
		await until(() => calls.some((c) => c.what === 'status:open'));
		w.dispatchEvent(new Event('error', { cancelable: true }));
		guarded(() => h.unmount());
		await tick();
		expect(calls).toEqual([
			{ what: 'status:connecting', inside: false },
			{ what: 'status:open', inside: false },
			{ what: `close:${UNMOUNTED.code}:${UNMOUNTED.reason}`, inside: false },
		]);
	});

	test('a lifecycle ended right after a worker failure reports one unmounted close', async () => {
		const calls: string[] = [];
		const { port1, port2 } = new MessageChannel();
		const got: LifeDown[] = [];
		port2.addEventListener('message', (e: MessageEvent<LifeDown>) =>
			got.push(e.data)
		);
		port2.start();
		const life = new PageLife(port1, {
			preamble: () => 'ticket',
			onClose: (c, r) => calls.push(`close:${c}:${r}`),
			onStatus: (s) => calls.push(`status:${s}`),
		});
		life.connect();
		await until(() => got.some((m) => m.t === 'connect'));
		port2.postMessage({ t: 'preamble', id: 1 }, []);
		await until(() => got.some((m) => m.t === 'preamble'));
		life.workerFailed();
		life.end();
		await tick();
		expect(calls).toEqual([
			'status:connecting',
			`close:${UNMOUNTED.code}:${UNMOUNTED.reason}`,
		]);
		port2.close();
	});

	test('a touch tap on the desktop focuses the keyboard field, a refused one does not', async () => {
		const box = container();
		const h = mount(box as never, recording().o);
		const [surface, kbd] = box.children;
		const tap = () => {
			for (const type of ['pointerdown', 'pointerup'])
				surface.dispatchEvent(
					Object.assign(new Event(type, { cancelable: true }), {
						pointerType: 'touch',
						pointerId: 1,
						button: 0,
						clientX: 5,
						clientY: 5,
					})
				);
		};
		tap();
		expect(kbd.focused).toBe(0);
		FakeWorker.all
			.at(-1)!
			.emit({ t: 'hello', w: 1280, h: 720, stripes: [[0, 720]] });
		tap();
		expect(kbd.focused).toBe(1);
		h.unmount();
		await tick();
	});

	test('a worker that cannot be created leaves nothing in the container', () => {
		const g = globalThis as unknown as Record<string, unknown>;
		g.Worker = crossOriginWorker;
		const box = container();
		expect(() => mount(box as never, recording().o)).toThrow('cross-origin');
		expect(box.children).toEqual([]);
		expect(env.window.active.size).toBe(0);
	});

	test('a container smaller than the smallest seam-free picture still holds it', () => {
		const box = container(160, 90);
		mount(box as never, recording().o);
		FakeWorker.all[0].emit({
			t: 'hello',
			w: 1920,
			h: 1080,
			stripes: [
				[0, 544],
				[544, 536],
			],
		});
		const surface = box.children[0];
		expect(parseFloat(surface.style.width)).toBeLessThanOrEqual(160);
		expect(parseFloat(surface.style.height)).toBeLessThanOrEqual(90);
	});

	test("the stripe <video>s get the page's .stripe rule through createVideo", () => {
		const box = container();
		mount(box as never, recording().o);
		const w = FakeWorker.all[0];
		w.emit({ t: 'hello', w: 1280, h: 720, stripes: [[0, 720]] });
		w.emit({ t: 'frames', parts: [{ i: 0, frame: { close() {} } }] });
		const videos = box.children[0].children.filter(
			(c: FakeEl) => c.tagName === 'video'
		);
		expect(videos.length).toBe(1);
		for (const [k, v] of Object.entries(STRIPE))
			expect(videos[0].style[k]).toBe(v as string);
	});
});
