import { afterEach, beforeEach, describe, expect, test } from 'bun:test';
import { mount } from '../src/embed/index';
import { fitHeight } from '../src/client/view';
import { FakeWorker, container, install } from './fakedom';
import type { Env } from './fakedom';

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
