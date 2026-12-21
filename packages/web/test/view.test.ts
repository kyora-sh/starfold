import { afterEach, beforeEach, describe, expect, test } from 'bun:test';
import { mount } from '../src/embed/index';
import type { MountOptions, ViewHandle } from '../src/embed/index';
import { fitHeight, fitsOneToOne, setupScroll } from '../src/client/view';
import { FakeResizeObserver, FakeWorker, container, install } from './fakedom';
import type { Env, FakeEl } from './fakedom';

const desk = { w: 1920, h: 1080 };
const measure = () => FakeResizeObserver.all.at(-1)!.fire();

describe('fitHeight', () => {
	test('server rounding leaves a 1:1 fit, even with one side clamped', () => {
		for (const dpr of [1, 1.25, 1.5, 2])
			for (const [w, h] of [
				[1920, 1080],
				[1927, 1081],
				[3024, 1081],
				[1927, 1700],
			]) {
				const port = { w: Math.round(w / dpr), h: Math.round(h / dpr) };
				for (const q of [1, 135])
					expect(fitHeight(desk, port, dpr, q, true, { w, h })).toBe(desk.h);
			}
	});

	test('slack beyond the rounding on the side that limits the fit is no 1:1', () => {
		for (const [w, h, tall] of [
			[1927, 1082, 1082],
			[1928, 1700, 1084],
			[1919, 1081, 1079],
		])
			expect(fitHeight(desk, { w, h }, 1, 1, true, { w, h })).toBe(tall);
	});

	test('all other fits still use the CSS size, even if the device box differs', () => {
		for (const [w, h, dpr, q] of [
			[1928, 1082, 1, 1],
			[1928, 1700, 1, 1],
			[3024, 1082, 1, 1],
			[3024, 1700, 2, 4],
			[1919, 1081, 1, 1],
			[1927, 1079, 1.25, 1],
			[3839, 2159, 2, 135],
			[125, 125, 1.25, 135],
			[1499, 899, 1.5, 4],
		]) {
			const port = { w: Math.round(w / dpr), h: Math.round(h / dpr) };
			expect(fitsOneToOne(desk, { w, h })).toBe(false);
			for (const contain of [true, false]) {
				const before = fitHeight(desk, port, dpr, q, contain);
				expect(fitHeight(desk, port, dpr, q, contain, { w, h })).toBe(before);
				if (w >= 1928 && h >= 1082) expect(before).toBeGreaterThan(desk.h);
			}
		}
	});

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

	test('only the rounded 1:1 fit aligns the surface to whole device pixels', () => {
		env.window.devicePixelRatio = 1.25;
		const { box, handle } = open(1539, 865);
		box.padding = 5.3;
		const surface = box.children[0];
		for (let i = 0; i < 2; i++) {
			measure();
			const r = surface.getBoundingClientRect();
			expect(r.left * 1.25).toBeCloseTo(7, 6);
			expect(r.top * 1.25).toBeCloseTo(7, 6);
			expect(r.height * 1.25).toBeCloseTo(1080, 6);
		}
		for (const [w, h] of [
			[1543, 866],
			[3072, 1728],
			[800, 450],
		]) {
			box.clientWidth = w;
			box.clientHeight = h;
			measure();
			expect(surface.style.left).toBe('');
			expect(surface.style.top).toBe('');
		}
		handle.unmount();
	});

	test('an observed pixel can decide alignment even when the fitted height stays the same', () => {
		FakeResizeObserver.supportDeviceBox();
		env.window.devicePixelRatio = 1.25;
		const { box, handle } = open(1536, 864);
		const surface = box.children[0];
		const observer = FakeResizeObserver.all[0];
		observer.fire({ inlineSize: 1919, blockSize: 1080 });
		expect(surface.style.height).toBe('864px');
		expect(surface.style.left).toBe('');
		box.clientHeight = 863.5;
		observer.fire({ inlineSize: 1920, blockSize: 1080 });
		expect(surface.style.height).toBe('864px');
		expect(surface.style.left).toBe('0px');
		handle.unmount();
	});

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

	function open(box: FakeEl, view?: MountOptions['view'], measured = true) {
		handle = mount(box as unknown as HTMLElement, {
			connect: { url: 'wss://host.example/ws' },
			view,
		});
		if (measured) measure();
		const worker = FakeWorker.all.at(-1)!;
		const hello = (w: number, h: number) => {
			const stripes = [0, h / 2].map((y) => [y, h / 2]);
			worker.emit({ t: 'hello', w, h, stripes });
			worker.emit({
				t: 'frames',
				parts: [0, 1].map((i) => ({ i, frame: { close() {} } })),
			});
		};
		hello(desk.w, desk.h);
		const top = box.children[0];
		const surface =
			top.tabIndex === 0 ? top : top.children.find((e) => e.tabIndex === 0)!;
		const port = surface.parentElement!;
		const video = () =>
			worker.posted
				.filter((m) => m.t === 'video')
				.map((m) => (m as { t: string; on: boolean }).on);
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
		const run = () => {
			const now = [...env.frames.values()];
			env.frames.clear();
			for (const f of now) f(1000);
		};
		const videos = () => surface.children.filter((e) => e.tagName === 'video');
		const resize = (w: number, h: number) => {
			box.clientWidth = w;
			box.clientHeight = h;
			measure();
		};
		return { port, surface, sent, at, run, videos, video, resize, hello };
	}

	test('fit stays the default, and an unknown view throws before a worker starts', () => {
		const box = container(800, 450);
		const { port, surface } = open(box);
		expect(parseFloat(surface.style.width)).toBeCloseTo(800, 6);
		expect(port).toBe(box);
		expect(box.children[0]).toBe(surface);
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

	for (const dpr of [1, 1.25, 1.5, 2, 3]) {
		test(`the surface and stripes at DPR ${dpr} use whole device pixels`, () => {
			env.window.devicePixelRatio = dpr;
			const box = container(400, 300);
			box.padding = 20.2;
			const { port, surface, videos } = open(box, '1:1');
			expect(port.parentElement).toBe(box);
			expect(surface.style.visibility).toBe('');
			expect(videos().length).toBeGreaterThan(0);
			for (const v of videos()) {
				expect(v.style.display).not.toBe('none');
				expect(v.style.visibility).not.toBe('hidden');
			}
			expect(port.style).toMatchObject({
				display: 'block',
				overflow: 'auto',
				direction: 'ltr',
				width: '100%',
				height: '100%',
			});
			const { left, top, width, height } = surface.getBoundingClientRect();
			expect(left * dpr).toBeCloseTo(Math.round(20.2 * dpr), 6);
			expect(top * dpr).toBeCloseTo(Math.round(20.2 * dpr), 6);
			expect(width).toBe(desk.w / dpr);
			expect(height).toBe(desk.h / dpr);
			const stripes = videos();
			expect(stripes).toHaveLength(2);
			for (const [i, stripe] of stripes.entries()) {
				const r = stripe.getBoundingClientRect();
				expect((r.top - top) * dpr).toBeCloseTo(i * 540, 6);
				expect(r.height * dpr).toBeCloseTo(540, 6);
				expect(r.width * dpr).toBeCloseTo(desk.w, 6);
				expect(stripe.style.imageRendering).toBe('');
			}
		});
	}

	test('a smaller desktop stays at the top left with room to spare', () => {
		const { port, surface, hello, resize } = open(container(400, 300), '1:1');
		hello(300, 180);
		expect(surface.getBoundingClientRect()).toMatchObject({
			left: 0,
			top: 0,
			right: 300,
			bottom: 180,
		});
		const r = port.getBoundingClientRect();
		expect(r.width).toBeGreaterThan(300);
		expect(r.height).toBeGreaterThan(180);
		resize(200, 300);
		expect(port.getBoundingClientRect().width).toBe(200);
		expect(surface.getBoundingClientRect().width).toBe(300);
		const wheel = new Event('wheel', { cancelable: true });
		port.dispatchEvent(wheel);
		expect(wheel.defaultPrevented).toBe(true);
		expect(port.style.touchAction).toBe('none');
		env.window.devicePixelRatio = 2;
		env.window.dispatchEvent(new Event('resize'));
		expect(surface.getBoundingClientRect()).toMatchObject({
			width: 150,
			height: 90,
		});
	});

	test('the wheel with Alt moves the view, without it the desktop', () => {
		const { port, surface, sent, run } = open(container(400, 300), '1:1');
		const wheel = (altKey: boolean, deltaMode = 0) => {
			const e = Object.assign(new Event('wheel', { cancelable: true }), {
				altKey,
				shiftKey: false,
				deltaMode,
				deltaX: 0,
				deltaY: 3,
				clientX: 100,
				clientY: 100,
			});
			surface.dispatchEvent(e);
			port.dispatchEvent(e);
			return e.defaultPrevented;
		};
		expect(wheel(true)).toBe(true);
		expect(wheel(true, 1)).toBe(true);
		expect(port.scrollTop).toBe(3 + 3 * 40);
		run();
		expect(sent()).toEqual([]);
		expect(wheel(false)).toBe(true);
		run();
		expect(port.scrollTop).toBe(123);
		expect(sent()).toEqual(['m,100,223', 'sp,0.0,3.0']);
	});

	test('unmount removes the port and its listeners', () => {
		const box = container(400, 300);
		const { port } = open(box, '1:1');
		expect(port.active.size).toBeGreaterThan(0);
		handle!.unmount();
		expect(box.children).toEqual([]);
		expect(port.active.size).toBe(0);
	});

	test('a captured pointer maps through the scrolled surface and clamps at the desktop edges', () => {
		env.window.devicePixelRatio = 2;
		const { port, sent, at } = open(container(400, 300), '1:1');
		at('pointermove', 200.4, 150);
		port.scrollLeft = 120.5;
		port.scrollTop = 90;
		at('pointerdown', 200.4, 150);
		at('pointermove', 460, 150);
		at('pointermove', 1000, -100);
		at('pointerup', -200, 600);
		expect(sent()).toEqual([
			'm,400,300',
			'm,641,480',
			'b,1,1',
			'm,1161,480',
			'm,1919,0',
			'm,0,1079',
			'b,1,0',
		]);
	});

	test('scroll end aligns both axes, including after a layout while scrolled', () => {
		env.window.devicePixelRatio = 1.25;
		const box = container(400, 300);
		box.padding = 5.3;
		const { port, surface, resize, sent } = open(box, '1:1');
		port.scrollLeft = 42.2;
		port.scrollTop = 16.3;
		port.dispatchEvent(new Event('scroll'));
		expect(port.scrollLeft).toBe(42.2);
		port.dispatchEvent(new Event('scrollend'));
		expect(port.scrollLeft).toBe(53 / 1.25);
		expect(port.scrollTop).toBe(16);
		resize(600, 400);
		const { left, top } = surface.getBoundingClientRect();
		expect(left * 1.25).toBeCloseTo(7 - 53, 6);
		expect(top * 1.25).toBeCloseTo(7 - 20, 6);
		expect(sent()).toEqual([]);
	});

	test('without scrollend the offset snaps after scrolling stops', async () => {
		const page = container();
		const surface = page.appendChild(container());
		const doc = env.document as { createElement(tag: string): FakeEl };
		const created = doc.createElement;
		doc.createElement = (tag: string) => {
			const e = created(tag);
			Reflect.deleteProperty(e, 'onscrollend');
			return e;
		};
		const scroll = setupScroll(surface as unknown as HTMLElement);
		doc.createElement = created;
		scroll.setMode('1:1');
		const port = surface.parentElement!;
		expect(port.parentElement).toBe(page);
		port.scrollLeft = 40.7;
		port.dispatchEvent(new Event('scroll'));
		expect(port.scrollLeft).toBe(40.7);
		await Bun.sleep(150);
		expect(port.scrollLeft).toBe(41);
		port.scrollLeft = 10.1;
		port.dispatchEvent(new Event('scroll'));
		scroll.dispose();
		await Bun.sleep(150);
		expect(port.scrollLeft).toBe(10.1);
	});

	test('the wheel scrolls the desktop at the pointer', () => {
		env.window.devicePixelRatio = 1.5;
		const { port, surface, sent, run } = open(container(400, 300), '1:1');
		port.scrollLeft = 60;
		const wheel = Object.assign(new Event('wheel', { cancelable: true }), {
			clientX: 200,
			clientY: 150,
			deltaMode: 0,
			deltaX: 0,
			deltaY: 40,
		});
		surface.dispatchEvent(wheel);
		run();
		expect(wheel.defaultPrevented).toBe(true);
		expect(sent()).toEqual(['m,390,225', 'sp,0.0,60.0']);
	});

	test('a tap and drag use the pixels under the fingers, a two-finger scroll their scale', () => {
		env.window.devicePixelRatio = 2;
		const { port, at, sent, run } = open(container(400, 300), '1:1');
		port.scrollLeft = 40;
		port.scrollTop = 25;
		at('pointerdown', 50, 60, 1);
		at('pointerup', 50, 60, 1);
		at('pointerdown', 70, 90, 1);
		at('pointermove', 120, 110, 1);
		at('pointerup', 120, 110, 1);
		at('pointerdown', 100, 100, 1);
		at('pointerdown', 200, 100, 2);
		at('pointermove', 200, 80, 2);
		run();
		expect(sent()).toEqual([
			'm,180,170',
			'b,1,1',
			'b,1,0',
			'm,220,230',
			'b,1,1',
			'm,320,270',
			'b,1,0',
			'sp,0.0,20.0',
		]);
	});

	test('a two-finger scroll sends nothing when the container collapses', () => {
		const { sent, at, run, resize } = open(container(400, 300), '1:1');
		for (const id of [1, 2]) at('pointerdown', 100 * id, 100, id);
		const n = sent().length;
		resize(0, 300);
		at('pointermove', 0, 290);
		at('pointermove', 150, 130, 2);
		run();
		expect(sent().slice(n)).toEqual([]);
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

	test('a captured mouse button is released if the container collapses', () => {
		const { sent, at, resize } = open(container(400, 300), '1:1');
		at('pointerdown', 200, 150);
		resize(0, 300);
		at('pointerup', 200, 150);
		expect(sent()).toEqual(['m,200,150', 'b,1,1', 'b,1,0']);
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
		at('pointerup', 200, 0);
		run();
		expect(sent().slice(n)).toEqual([]);
	});

	test('the same measured device pixel enables the picture and video', () => {
		const box = container(400, 40);
		const { port, surface, video, resize } = open(box, '1:1', false);
		const visible = (on: boolean) => {
			expect(video().at(-1)).toBe(on);
			expect(surface.style.visibility).toBe(on ? '' : 'hidden');
		};
		expect(video()).toEqual([false]);
		visible(false);
		box.padding = 19.75;
		measure();
		visible(false);
		env.window.devicePixelRatio = 2;
		env.window.dispatchEvent(new Event('resize'));
		visible(true);
		resize(39.99, 400);
		visible(false);
		resize(40, 400);
		visible(true);
		env.window.devicePixelRatio = 1;
		env.media.at(-1)!.dispatchEvent(new Event('change'));
		visible(false);
		handle!.setView('fit');
		measure();
		visible(true);
		const posts = video().length;
		handle!.setView('1:1');
		expect(video().length).toBe(posts + 1);
		visible(false);
		resize(400, 300);
		visible(true);
		expect(port.style.overflow).toBe('auto');
	});

	test('a tap after scrolling is a tap of its own', () => {
		const { port, at, sent } = open(container(400, 300), '1:1');
		at('pointerdown', 100, 100, 1);
		at('pointerup', 100, 100, 1);
		port.scrollLeft = 200;
		at('pointerdown', 110, 100, 1);
		at('pointerup', 110, 100, 1);
		expect(sent().slice(-3)).toEqual(['m,310,100', 'b,1,1', 'b,1,0']);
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

	test('setView restores fit and starts each 1:1 view at the origin', () => {
		const box = container(960, 540);
		const { surface, sent, at } = open(box);
		const port = () => surface.parentElement!;
		const styles = () =>
			[box, surface, ...surface.children].map((e) => e.style);
		const fitted = structuredClone(styles());
		handle!.setView('1:1');
		measure();
		expect(port()).not.toBe(box);
		expect(port().parentElement).toBe(box);
		expect(port().style.overflow).toBe('auto');
		expect(surface.style.width).toBe('1920px');
		port().scrollLeft = 100;
		port().scrollTop = 70;
		at('pointermove', 480, 270);
		expect(sent().at(-1)).toBe('m,580,340');
		handle!.setView('fit');
		expect(port()).toBe(box);
		expect(box.children[0]).toBe(surface);
		expect(styles()).toEqual(fitted);
		at('pointermove', 480, 270);
		expect(sent().at(-1)).toBe('m,960,540');
		handle!.setView('1:1');
		measure();
		expect([port().scrollLeft, port().scrollTop]).toEqual([0, 0]);
	});
});
