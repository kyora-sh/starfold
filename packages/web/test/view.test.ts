import { afterEach, beforeEach, describe, expect, test } from 'bun:test';
import { mount } from '../src/embed/index';
import type { MountOptions, ViewHandle } from '../src/embed/index';
import { cropSize, fitHeight } from '../src/client/view';
import { FakeResizeObserver, FakeWorker, container, install } from './fakedom';
import type { Env, FakeEl } from './fakedom';

const desk = { w: 1920, h: 1080 };

describe('fitHeight', () => {
	test('an exact 2x fit loses no row to rounding, at any ratio', () => {
		for (let h = 480; h <= 2160; h += 2)
			for (const dpr of [1, 1.1, 1.25, 1.5, 1.8, 2]) {
				const port = { w: (h * 4) / dpr, h: (h * 2) / dpr };
				for (const ratio of [dpr, Math.fround(dpr)])
					expect(fitHeight({ w: h * 2, h }, port, ratio, h / 2, true)).toBe(
						2 * h
					);
			}
	});

	test('a pixel less than 2x is not 2x', () => {
		for (const h of [480, 1080, 1440, 2160])
			for (const dpr of [1, Math.fround(1.8), 2]) {
				const port = { w: h * 4, h: (2 * h - 1) / dpr };
				expect(fitHeight({ w: h * 2, h }, port, dpr, 1, true)).toBeLessThan(
					2 * h
				);
			}
	});

	test('other heights are whole stripe steps, or the exact fit when contained', () => {
		expect(fitHeight(desk, { w: 1920, h: 1079 }, 2, 1, false)).toBe(2158);
		expect(fitHeight(desk, { w: 1000, h: 600 }, 1.5, 4, false)).toBe(840);
		expect(fitHeight(desk, { w: 100, h: 100 }, 1, 135, false)).toBe(135);
		expect(fitHeight(desk, { w: 100, h: 100 }, 1, 135, true)).toBe(56.25);
	});
});

describe('cropSize', () => {
	test('1:1 is one desktop pixel per device pixel, cut to the viewport', () => {
		for (const dpr of [1, 1.100000023841858, 1.25, 1.5, 2, 3])
			expect(cropSize(desk, { w: 800, h: 450 }, dpr)).toEqual({
				w: Math.min(1920, Math.floor(800 * dpr)),
				h: Math.min(1080, Math.floor(450 * dpr)),
			});
		const ratio = Math.fround(1.8);
		expect(cropSize(desk, { w: 1000, h: 500 }, ratio)).toEqual({
			w: 1800,
			h: 900,
		});
		expect(cropSize(desk, { w: 1401.6, h: 900 }, 1.25).w).toBe(1752);
		expect(cropSize(desk, { w: 1600, h: 900 }, 2)).toEqual(desk);
	});
});

describe('the picture of an embed', () => {
	let env: Env;
	beforeEach(() => {
		env = install();
	});
	afterEach(() => env.restore());

	function open(w: number, h: number, split = 540) {
		const box = container(w, h);
		const handle = mount(box as unknown as HTMLElement, {
			connect: { url: 'wss://host.example/ws' },
		});
		const worker = FakeWorker.all[0];
		const stripes = [
			[0, split],
			[split, 1080 - split],
		];
		worker.emit({ t: 'hello', ...desk, stripes });
		const paint = () =>
			worker.emit({
				t: 'frames',
				parts: [0, 1].map((i) => ({ i, frame: { close() {} } })),
			});
		const rendering = () =>
			box.children[0].children
				.filter((e) => e.tagName === 'video' || e.tagName === 'canvas')
				.map((e) => e.style.imageRendering);
		return { box, handle, worker, paint, rendering };
	}

	test('is pixelated at exactly 2x only, in stripes made before and after', () => {
		const { box, handle, paint, rendering } = open(1920, 1080);
		paint();
		expect(rendering()).toEqual(['', '', '']);
		env.window.devicePixelRatio = 2;
		env.media.at(-1)!.dispatchEvent(new Event('change'));
		expect(rendering()).toEqual(['pixelated', 'pixelated', 'pixelated']);
		env.window.devicePixelRatio = 1.5;
		env.media.at(-1)!.dispatchEvent(new Event('change'));
		expect(rendering()).toEqual(['', '', '']);
		handle.unmount();
		expect(box.children.length).toBe(0);
	});

	test('is pixelated by its size on the screen, not by the pixel ratio', () => {
		const sharp = ['pixelated', 'pixelated', 'pixelated'];
		const smooth = ['', '', ''];
		for (const [w, h, ratio, split, want] of [
			[1920, 1080, 2, 540, sharp],
			[3840, 2160, 1, 540, sharp],
			[2560, 1440, 1.5, 540, sharp],
			[1984, 1116, 2, 544, sharp],
			[960, 540, 2, 540, smooth],
			[1920, 1080, 1, 540, smooth],
			[1920, 1078, 2, 540, smooth],
		] as const) {
			env.window.devicePixelRatio = ratio;
			FakeWorker.all = [];
			const { handle, paint, rendering } = open(w, h, split);
			paint();
			expect([w, h, ratio, rendering()]).toEqual([w, h, ratio, want]);
			handle.unmount();
		}
	});

	test('is pixelated in a browser that only has the canvas, and after a switch to it', () => {
		env.window.devicePixelRatio = 2;
		const { handle, worker, paint, rendering } = open(1920, 1080);
		paint();
		worker.emit({ t: 'surface', s: 'canvas' });
		expect(rendering()).toEqual(['pixelated']);
		worker.emit({ t: 'surface', s: 'video' });
		paint();
		expect(rendering()).toEqual(['pixelated', 'pixelated', 'pixelated']);
		handle.unmount();
		delete (globalThis as Record<string, unknown>).MediaStreamTrackGenerator;
		FakeWorker.all = [];
		const canvas = open(1920, 1080);
		expect(canvas.rendering()).toEqual(['pixelated']);
		canvas.handle.unmount();
	});

	test('is twice its size in device pixels, and fits again when the stripes change', () => {
		env.window.devicePixelRatio = 2;
		const { box, handle, worker, paint, rendering } = open(1984, 1116, 544);
		const size = () =>
			['width', 'height'].map(
				(k) => +parseFloat(box.children[0].style[k]).toFixed(6)
			);
		paint();
		expect(size()).toEqual([1920, 1080]);
		expect(rendering()).toEqual(['pixelated', 'pixelated', 'pixelated']);
		const stripes = [0, 540].map((y) => ({ y, h: 540 }));
		worker.emit({ t: 'codec', ...desk, stripes });
		paint();
		expect(size()).toEqual([1984, 1116]);
		expect(rendering()).toEqual(['', '', '']);
		handle.unmount();
	});

	test('follows a pixel ratio that only a window resize tells of', () => {
		const { handle, paint, rendering } = open(1920, 1080);
		paint();
		for (const [ratio, want] of [
			[2, 'pixelated'],
			[3, ''],
			[2, 'pixelated'],
		] as const) {
			env.window.devicePixelRatio = ratio;
			env.window.dispatchEvent(new Event('resize'));
			expect(rendering()).toEqual([want, want, want]);
			expect(env.media.filter((m) => m.active.size).length).toBe(1);
		}
		handle.unmount();
		const left = [...env.window.active].filter((l) => l.startsWith('resize'));
		expect(left).toEqual([]);
	});

	test('follows the pixel ratio with one listener, gone after unmount', () => {
		const { handle } = open(800, 450);
		for (const ratio of [1.25, 2, 1]) {
			env.window.devicePixelRatio = ratio;
			env.media.at(-1)!.dispatchEvent(new Event('change'));
			expect(env.media.at(-1)!.query).toBe(`(resolution: ${ratio}dppx)`);
			expect(env.media.filter((m) => m.active.size).length).toBe(1);
		}
		handle.unmount();
		expect(env.media.filter((m) => m.active.size)).toEqual([]);
	});
});

describe('a 1:1 embed', () => {
	let env: Env;
	let handle: ViewHandle | null = null;
	beforeEach(() => {
		env = install();
	});
	afterEach(() => {
		handle?.unmount();
		handle = null;
		env.restore();
	});

	/** An embed of a desktop in two stripes, with a frame in each `<video>`. */
	function open(box: FakeEl, view?: MountOptions['view']) {
		handle = mount(box as unknown as HTMLElement, {
			connect: { url: 'wss://host.example/ws' },
			view,
		});
		FakeResizeObserver.all.at(-1)!.fire();
		const worker = FakeWorker.all[0];
		const hello = (w: number, h: number) => {
			const stripes = [0, h / 2].map((y) => [y, h / 2]);
			worker.emit({ t: 'hello', w, h, stripes });
			worker.emit({
				t: 'frames',
				parts: [0, 1].map((i) => ({ i, frame: { close() {} } })),
			});
		};
		hello(desk.w, desk.h);
		const surface = box.children[0];
		const sent = () =>
			worker.posted
				.filter((m) => m.t === 'send')
				.map((m) => (m as unknown as { d: string }).d);
		const at = (type: string, x: number, y: number, id = 0, button = 0) =>
			surface.dispatchEvent(
				Object.assign(new Event(type, { cancelable: true }), {
					pointerType: id ? 'touch' : 'mouse',
					pointerId: id,
					button,
					clientX: x,
					clientY: y,
				})
			);
		let t = 1000;
		/** Runs animation frames `ms` apart until none is queued, or `max` ran. */
		const run = (max = 1000, ms = 16) => {
			for (let n = 0; n < max && env.frames.size; n++) {
				const now = [...env.frames.values()];
				env.frames.clear();
				t += ms;
				for (const f of now) f(t);
			}
		};
		const videos = () => surface.children.filter((e) => e.tagName === 'video');
		/** The desktop pixel at the surface's top left corner, as the first stripe shows it. */
		const origin = () => {
			const ratio = env.window.devicePixelRatio as number;
			const { left, top } = videos()[0].style;
			return [left, top].map((v) => Math.round(-parseFloat(v) * ratio) + 0);
		};
		const resize = (w: number, h: number) => {
			box.clientWidth = w;
			box.clientHeight = h;
			FakeResizeObserver.all.at(-1)!.fire();
		};
		return { surface, sent, at, run, videos, origin, resize, hello };
	}

	test('fit stays the default, and an unknown view throws before a worker starts', () => {
		const { surface } = open(container(800, 450));
		expect(parseFloat(surface.style.width)).toBeCloseTo(800, 6);
		expect(surface.style.overflow).toBe('');
		const workers = FakeWorker.all.length;
		for (const view of ['huge', null])
			expect(() =>
				mount(container() as unknown as HTMLElement, {
					connect: { url: 'wss://host.example/ws' },
					view: view as 'fit',
				})
			).toThrow(TypeError);
		expect(FakeWorker.all.length).toBe(workers);
	});

	test('setView does nothing after unmount', () => {
		open(container());
		expect(() => handle!.setView('huge' as 'fit')).toThrow(TypeError);
		handle!.unmount();
		handle!.setView('huge' as 'fit');
	});

	test('the stripes are placed in device pixels, out of reach of the page', () => {
		env.window.devicePixelRatio = 2;
		const { surface, videos, at, run, origin } = open(
			container(400, 300),
			'1:1'
		);
		expect(surface.style).toMatchObject({
			width: '400px',
			height: '300px',
			overflow: 'hidden',
			direction: 'ltr',
		});
		const size = { width: '960px', height: '270px', imageRendering: '' };
		const free = { maxWidth: 'none', maxHeight: 'none' };
		for (const v of videos())
			expect(v.style).toMatchObject({ ...size, ...free });
		expect(videos().map((v) => parseFloat(v.style.top))).toEqual([0, 270]);
		at('pointermove', 399.5, 299.5);
		run();
		expect(origin()).toEqual([1120, 480]);
		expect(videos().map((v) => v.style.left)).toEqual(['-560px', '-560px']);
		expect(videos().map((v) => v.style.top)).toEqual(['-240px', '30px']);
	});

	test('pointer positions are device pixels, and every corner is reached by panning', () => {
		env.window.devicePixelRatio = 2;
		const { sent, at, run } = open(container(400, 300), '1:1');
		at('pointermove', 200, 150);
		run();
		expect(sent().at(-1)).toBe('m,400,300');
		at('pointermove', 399.75, 299.75);
		expect(sent().at(-1)).toBe('m,799,599');
		run();
		expect(sent().at(-1)).toBe('m,1919,1079');
		at('pointermove', 0, 0);
		run();
		expect(sent().at(-1)).toBe('m,0,0');
	});

	test('a drag outside the surface acts on the nearest pixel in sight', () => {
		env.window.devicePixelRatio = 2;
		const { sent, at } = open(container(400, 300), '1:1');
		at('pointerdown', 200, 150);
		at('pointermove', 460, 150);
		at('pointerup', 460, 150);
		expect(sent().slice(-4)).toEqual([
			'm,400,300',
			'b,1,1',
			'm,799,300',
			'b,1,0',
		]);
	});

	test('passing through the edge or clicking there pans nothing', () => {
		const { at, run, origin } = open(container(400, 300), '1:1');
		at('pointermove', 399, 150);
		run(8);
		at('pointermove', 200, 150);
		run();
		at('pointermove', 399, 150);
		run(8);
		at('pointerdown', 399, 150);
		run();
		at('pointerup', 399, 150);
		run();
		expect(origin()).toEqual([0, 0]);
		at('pointermove', 398, 150);
		run();
		expect(origin()).toEqual([1520, 0]);
	});

	test('each edge has its own wait', () => {
		const { at, run, origin } = open(container(400, 300), '1:1');
		at('pointermove', 399, 150);
		run(60);
		const [x] = origin();
		expect(x).toBeGreaterThan(0);
		at('pointermove', 0, 150);
		run(10);
		expect(origin()).toEqual([x, 0]);
		run(10);
		expect(origin()[0]).toBeLessThan(x);
		// at the left end, the wait at the bottom goes on
		at('pointermove', 0, 299);
		run();
		expect(origin()).toEqual([0, 780]);
	});

	test('a view panned to the end stays still under a pointer at the edge', () => {
		const { sent, at, run, origin } = open(container(400, 300), '1:1');
		at('pointermove', 200, 299);
		run();
		expect(origin()).toEqual([0, 780]);
		const n = sent().length;
		at('pointermove', 201, 299);
		run();
		expect(env.frames.size).toBe(0);
		expect(sent().slice(n)).toEqual(['m,201,1079']);
		expect(origin()).toEqual([0, 780]);
	});

	test('slow panning reports a position once', () => {
		const { sent, at, run, origin } = open(container(400, 300), '1:1');
		at('pointermove', 378, 150);
		const n = sent().length;
		run(200);
		const moves = sent().slice(n);
		expect(origin()[0]).toBeGreaterThan(5);
		expect(moves.length).toBeGreaterThan(5);
		expect(new Set(moves).size).toBe(moves.length);
	});

	test('panning stops when the pointer or the attention leaves', () => {
		const { surface, sent, at, run } = open(container(400, 300), '1:1');
		run(); // the embed's own frames, measuring the refresh rate
		for (const stop of [
			() => at('pointerleave', 401, 150),
			() => surface.dispatchEvent(new Event('pointercancel')),
			() => env.window.dispatchEvent(new Event('blur')),
			() => env.document.dispatchEvent(new Event('visibilitychange')),
		]) {
			at('pointermove', 399, 150);
			const before = sent().length;
			run(16);
			expect(sent().length).toBeGreaterThan(before);
			expect(env.frames.size).toBe(1);
			stop();
			expect(env.frames.size).toBe(0);
			const n = sent().length;
			run();
			expect(sent().length).toBe(n);
		}
	});

	test('fit ends a pan that was waiting', () => {
		const { at, run, origin } = open(container(400, 300), '1:1');
		at('pointermove', 399, 150);
		run(5);
		handle!.setView('fit');
		handle!.setView('1:1');
		run();
		expect(origin()).toEqual([0, 0]);
		at('pointermove', 399, 150);
		run();
		expect(origin()).toEqual([1520, 0]);
	});

	test("a container's padding and fractions are not room for the desktop", () => {
		env.window.devicePixelRatio = 1.5;
		const box = container(400, 300);
		box.padding = 20.2;
		const { surface, sent, at, run } = open(box, '1:1');
		FakeResizeObserver.all.at(-1)!.fire();
		// 359.6 x 259.6 CSS px
		const [w, h] = [539, 389];
		expect(surface.style.flexShrink).toBe('0');
		expect(parseFloat(surface.style.width) * 1.5).toBeCloseTo(w, 6);
		expect(parseFloat(surface.style.height) * 1.5).toBeCloseTo(h, 6);
		at('pointermove', (w - 0.5) / 1.5, (h - 0.5) / 1.5);
		expect(sent().at(-1)).toBe(`m,${w - 1},${h - 1}`);
		run();
		expect(sent().at(-1)).toBe('m,1919,1079');
		handle!.setView('fit');
		expect(surface.style.flexShrink).toBe('');
		// the fit of the whole 400 x 300: 336 device px high, stripes of 540 rows a step of 2
		expect(parseFloat(surface.style.width)).toBeCloseTo(
			(336 * 16) / 9 / 1.5,
			6
		);
	});

	test('a position anywhere on a pixel is that pixel, at every ratio', () => {
		for (const ratio of [1, 1.1, 1.25, 1.5, 2, 3]) {
			env.window.devicePixelRatio = ratio;
			FakeWorker.all = [];
			const { sent, at } = open(container(400, 300), '1:1');
			for (const n of [0, 1, 150, 151, 298])
				for (const part of [0, 0.5, 0.96875]) {
					// the last 1/64 of a pixel can be the start of the next, unless both are exact
					if (part > 0.9 && 64 % ratio) continue;
					// as a browser rounds it, down to 1/64 CSS px
					const p = Math.floor(((n + part) / ratio) * 64) / 64;
					at('pointermove', p, p);
					const moved = sent().findLast((s) => s.startsWith('m'));
					expect([ratio, part, moved]).toEqual([ratio, part, `m,${n},${n}`]);
					at('pointermove', 200, 150);
				}
			handle!.unmount();
		}
	});

	test('a container without a size keeps the pan and sends no position', () => {
		const { sent, at, run, origin, resize } = open(container(400, 300), '1:1');
		at('pointermove', 399, 299);
		run(40);
		const was = origin();
		expect(Math.min(...was)).toBeGreaterThan(0);
		for (const id of [1, 2]) at('pointerdown', 100 * id, 100, id);
		const n = sent().length;
		for (const [w, h, y] of [
			[0, 300, 130],
			[400, 0, 180],
		]) {
			resize(w, h);
			at('pointermove', 0, 290);
			at('pointermove', 150, y, 2);
			run();
		}
		expect(sent().slice(n)).toEqual([]);
		resize(400, 300);
		expect(origin()).toEqual(was);
		at('pointermove', 200, 150);
		expect(sent().at(-1)).toBe(`m,${was[0] + 200},${was[1] + 150}`);
	});

	test('a finger on a container that lost its size clicks and drags nothing', () => {
		for (const moved of [0, 30]) {
			FakeWorker.all = [];
			const { sent, at, resize } = open(container(400, 300), '1:1');
			at('pointerdown', 100, 100, 1);
			const n = sent().length;
			resize(400, 0);
			if (moved) at('pointermove', 100 + moved, 100, 1);
			at('pointerup', 100 + moved, 100, 1);
			expect(sent().slice(n)).toEqual([]);
			handle!.unmount();
		}
	});

	test('a button held by a finger is released when the size is gone', () => {
		const { sent, at, resize } = open(container(400, 300), '1:1');
		at('pointerdown', 100, 100, 1);
		at('pointermove', 130, 100, 1);
		const n = sent().length;
		resize(400, 0);
		at('pointerup', 130, 100, 1);
		expect(sent().slice(n)).toEqual(['b,1,0']);
	});

	test('a scroll goes on under the fingers after the view changed', () => {
		const { sent, at, run, resize } = open(container(400, 300));
		for (const id of [1, 2]) at('pointerdown', 100 * id, 100, id);
		at('pointermove', 200, 90, 2);
		run();
		let n = sent().length;
		const next = (x: number, y: number) => {
			n = sent().length;
			at('pointermove', x, y, 2);
			run();
			return sent().slice(n);
		};
		handle!.setView('1:1');
		expect(next(200, 80)).toEqual(['m,150,95', 'sp,0.0,5.0']);
		expect(next(200, 70)).toEqual(['sp,0.0,5.0']);
		resize(140, 300);
		expect(next(200, 60)).toEqual(['m,139,95', 'sp,0.0,5.0']);
	});

	test('a finger ends a pan by the mouse', () => {
		const { sent, at, run, origin } = open(container(400, 300), '1:1');
		at('pointermove', 399, 150);
		run(8);
		at('pointerdown', 100, 100, 1);
		run();
		at('pointerup', 100, 100, 1);
		expect(origin()).toEqual([0, 0]);
		expect(sent().slice(-3)).toEqual(['m,100,100', 'b,1,1', 'b,1,0']);
	});

	test('a finger dragging at the edge does not pan', () => {
		const { sent, at, run, origin } = open(container(400, 300), '1:1');
		at('pointerdown', 300, 150, 1);
		at('pointermove', 395, 150, 1);
		run(100);
		expect(origin()).toEqual([0, 0]);
		expect(sent().at(-1)).toBe('m,395,150');
	});
	test('three fingers scroll what is under them, and do not pan', () => {
		const { sent, at, run, origin } = open(container(400, 300), '1:1');
		for (const id of [1, 2, 3]) at('pointerdown', 100 * id, 200, id);
		for (const id of [1, 2, 3]) at('pointermove', 100 * id - 60, 170, id);
		run();
		expect(origin()).toEqual([0, 0]);
		expect(sent()).toEqual(['m,150,200', 'sp,60.0,30.0']);
	});
	test('a tap after the view moved is a tap of its own', () => {
		const { sent, at, run, origin, hello } = open(container(400, 300), '1:1');
		at('pointermove', 399, 150);
		run();
		expect(origin()).toEqual([1520, 0]);
		const tap = (x: number) => {
			at('pointerdown', x, 100, 1);
			at('pointerup', x, 100, 1);
			return sent().findLast((s) => s.startsWith('m'));
		};
		expect(tap(100)).toBe('m,1620,100');
		hello(800, 1080);
		expect(origin()).toEqual([400, 0]);
		expect(tap(120)).toBe('m,520,100');
	});

	test('a finger lifted after the view moved under it drops where it is', () => {
		const { sent, at, run, resize } = open(container(400, 300), '1:1');
		const drag = () => {
			at('pointerdown', 200, 150, 1);
			at('pointermove', 300, 150, 1);
			at('pointermove', 399, 150);
			run();
		};
		const drop = () => {
			const n = sent().length;
			at('pointerup', 300, 150, 1);
			return sent().slice(n);
		};
		at('pointerdown', 200, 150, 1);
		at('pointermove', 300, 150, 1);
		expect(drop()).toEqual(['b,1,0']);
		drag();
		expect(drop()).toEqual(['m,1820,150', 'b,1,0']);
		drag();
		resize(600, 300);
		expect(drop()).toEqual(['m,1620,150', 'b,1,0']);
		resize(400, 300);
		drag();
		handle!.setView('fit');
		handle!.setView('1:1');
		expect(drop()).toEqual(['m,300,150', 'b,1,0']);
		drag();
		handle!.setView('fit');
		expect(drop()).toEqual(['m,1446,723', 'b,1,0']);
	});
	test('a scroll goes on under the fingers back in fit, and after the mouse moved', () => {
		const { sent, at, run } = open(container(480, 270), '1:1');
		const scroll = (y: number) => {
			const n = sent().length;
			at('pointermove', 200, y, 2);
			run();
			return sent().slice(n);
		};
		for (const id of [1, 2]) at('pointerdown', 100 * id, 100, id);
		expect(scroll(90)).toEqual(['m,150,100', 'sp,0.0,5.0']);
		for (const type of ['pointermove', 'pointerdown', 'pointerup']) {
			at(type, 300, 200);
			expect(scroll(90)).toEqual(['m,150,100']);
		}
		expect(scroll(80)).toEqual(['sp,0.0,5.0']);
		handle!.setView('fit');
		expect(scroll(70)).toEqual(['m,600,360', 'sp,0.0,20.0']);
		expect(scroll(60)).toEqual(['sp,0.0,20.0']);
	});

	test('a scroll is sent before the pointer goes elsewhere', () => {
		const { sent, at, run } = open(container(480, 270), '1:1');
		for (const id of [1, 2]) at('pointerdown', 100 * id, 100, id);
		at('pointermove', 200, 90, 2);
		at('pointermove', 300, 200);
		run();
		expect(sent()).toEqual(['m,150,100', 'sp,0.0,5.0', 'm,300,200']);
	});

	test('two fingers put down in 1:1 scroll what is under them in fit', () => {
		const { sent, at, run } = open(container(480, 270), '1:1');
		for (const id of [1, 2]) at('pointerdown', 100 * id, 100, id);
		handle!.setView('fit');
		at('pointermove', 200, 90, 2);
		run();
		expect(sent()).toEqual(['m,600,400', 'sp,0.0,20.0']);
	});

	test('three fingers that scrolled in fit go on scrolling in 1:1, where they are', () => {
		const { sent, at, run, origin } = open(container(400, 300));
		for (const id of [1, 2, 3]) at('pointerdown', 100 * id, 100, id);
		handle!.setView('1:1');
		const n = sent().length;
		for (const id of [1, 2, 3]) at('pointermove', 100 * id, 70, id);
		run();
		expect(sent().slice(n)).toEqual(['m,200,100', 'sp,0.0,30.0']);
		expect(origin()).toEqual([0, 0]);
	});
	test('the wheel scrolls where the pointer is, not where a pan would take it', () => {
		const { surface, sent, at, run } = open(container(400, 300), '1:1');
		const wheel = () =>
			surface.dispatchEvent(
				Object.assign(new Event('wheel', { cancelable: true }), {
					clientX: 399,
					clientY: 150,
					deltaMode: 0,
					deltaX: 0,
					deltaY: 40,
				})
			);
		at('pointermove', 399, 150);
		run(20);
		const n = sent().length;
		wheel();
		run();
		expect(sent().slice(n)).toEqual(['sp,0.0,40.0']);
	});

	test('the mouse on a surface that lost its size presses and scrolls nothing', () => {
		const { surface, sent, at, run, resize } = open(container(400, 300), '1:1');
		at('pointermove', 200, 150);
		resize(400, 0);
		const n = sent().length;
		surface.dispatchEvent(
			Object.assign(new Event('wheel', { cancelable: true }), {
				clientX: 200,
				clientY: 0,
				deltaMode: 0,
				deltaX: 0,
				deltaY: 40,
			})
		);
		at('pointerdown', 200, 0);
		run();
		expect(sent().slice(n)).toEqual([]);
	});

	test('a container without a device pixel of room gets no video in 1:1', () => {
		const box = container(400, 40);
		const open1 = (view: 'fit' | '1:1') => {
			handle = mount(box as unknown as HTMLElement, {
				connect: { url: 'wss://host.example/ws' },
				view,
			});
			const worker = FakeWorker.all.at(-1)!;
			return () =>
				worker.posted
					.filter((m) => m.t === 'video')
					.map((m) => (m as unknown as { on: boolean }).on);
		};
		box.padding = 20;
		const fitted = open1('fit');
		FakeResizeObserver.all.at(-1)!.fire();
		expect(fitted()).toEqual([true]);
		handle!.setView('1:1');
		expect(fitted()).toEqual([true, false]);
		handle!.setView('fit');
		expect(fitted()).toEqual([true, false, true]);
		handle!.unmount();

		const video = open1('1:1');
		FakeResizeObserver.all.at(-1)!.fire();
		expect(video()).toEqual([false]);
		box.padding = 19.75; // half a CSS px is left
		FakeResizeObserver.all.at(-1)!.fire();
		expect(video()).toEqual([false]);
		env.window.devicePixelRatio = 2;
		env.window.dispatchEvent(new Event('resize'));
		expect(video()).toEqual([false, true]);
	});

	test('a tap after a pan is a tap of its own', () => {
		const { sent, at, run } = open(container(400, 300), '1:1');
		const tap = (x: number) => {
			at('pointerdown', x, 100, 1);
			at('pointerup', x, 100, 1);
			return sent().findLast((s) => s.startsWith('m'));
		};
		expect(tap(100)).toBe('m,100,100');
		at('pointermove', 399, 150);
		run();
		expect(tap(110)).toBe('m,1630,100');
	});

	test('a tap after the desktop was resized is a tap of its own', () => {
		const { sent, at, hello } = open(container(400, 300), '1:1');
		const tap = (x: number) => {
			at('pointerdown', x, 100, 1);
			at('pointerup', x, 100, 1);
			return sent().findLast((s) => s.startsWith('m'));
		};
		expect(tap(100)).toBe('m,100,100');
		expect(tap(110)).toBe('m,100,100');
		hello(800, 1080);
		expect(tap(120)).toBe('m,120,100');
	});

	test('setView switches both ways and back to the same fit', () => {
		const { surface, sent, at } = open(container(960, 540));
		const styles = () => [surface, ...surface.children].map((e) => e.style);
		const fitted = structuredClone(styles());
		handle!.setView('1:1');
		expect(surface.children[0].style.width).toBe('1920px');
		at('pointermove', 480, 270);
		expect(sent().at(-1)).toBe('m,480,270');
		handle!.setView('fit');
		expect(styles()).toEqual(fitted);
		at('pointermove', 480, 270);
		expect(sent().at(-1)).toBe('m,960,540');
	});
});
