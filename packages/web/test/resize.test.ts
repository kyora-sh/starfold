import { afterEach, beforeEach, expect, test } from 'bun:test';
import { createResize } from '../src/client/resize';
import { deviceBox } from '../src/client/view';
import { FakeResizeObserver, container, install } from './fakedom';
import type { Env } from './fakedom';

let env: Env;
beforeEach(() => {
	env = install();
});
afterEach(() => env.restore());

const viewport = () => ({ w: window.innerWidth, h: window.innerHeight });

test('deviceBox works out the size without device pixel observations', () => {
	const el = container(803.4, 720.5);
	env.window.innerWidth = 803;
	env.window.innerHeight = 721;
	env.window.devicePixelRatio = 1.25;
	const box = deviceBox(el as never, viewport, () => {});
	expect(box.size()).toEqual({ w: 1003, h: 901 });
	FakeResizeObserver.all[0].fire();
	expect(box.size()).toEqual({ w: 1004, h: 900 });
	env.window.devicePixelRatio = Math.fround(1.8);
	env.window.innerWidth = 1200;
	env.window.innerHeight = 600;
	expect(box.size()).toEqual({ w: 2160, h: 1080 });
});

test('deviceBox drops a measurement once the size is another', () => {
	FakeResizeObserver.supportDeviceBox();
	env.window.devicePixelRatio = 2;
	let changes = 0;
	const el = container(1279.5, 719.5);
	const box = deviceBox(el as never, viewport, () => changes++);
	const observer = FakeResizeObserver.all[0];
	expect(observer.box).toBe('device-pixel-content-box');
	observer.fire({ inlineSize: 2559, blockSize: 1439 });
	expect(box.size()).toEqual({ w: 2559, h: 1439 });
	env.window.innerWidth = 1279;
	expect(box.size()).toEqual({ w: 2558, h: 1440 });
	env.window.innerWidth = 1280;
	env.window.devicePixelRatio = 1;
	expect(box.size()).toEqual({ w: 1279, h: 719 });
	env.window.devicePixelRatio = 2;
	observer.fire({ inlineSize: 1280, blockSize: 720 });
	expect(box.size()).toEqual({ w: 2559, h: 1439 });
	el.clientHeight = 750;
	observer.fire({ inlineSize: 2559, blockSize: 1500 });
	expect(box.size()).toEqual({ w: 2560, h: 1440 });
	expect(changes).toBe(3);
	box.dispose();
	expect(observer.disconnected).toBe(true);
});

function start(override: string | null) {
	const sent: string[] = [];
	const resize = createResize(
		{ send: (s) => sent.push(s) },
		container(1279, 720) as never,
		viewport,
		() => {},
		override
	);
	resize.setup({ scale: 1.5 });
	return { sent, ...resize };
}

test('numeric and server scales round CSS sizes, device floors and follows the ratio', async () => {
	env.window.innerWidth = 803;
	env.window.devicePixelRatio = 1.25;
	const device = start('device');
	expect(device.sent).toEqual(['sz,1003,900']);
	env.window.devicePixelRatio = 2;
	env.media.at(-1)!.dispatchEvent(new Event('change'));
	const server = start(null);
	const number = start('1.25');
	expect(server.sent).toEqual(['sz,1205,1080']);
	expect(number.sent).toEqual(['sz,1004,900']);
	await Bun.sleep(300);
	expect(device.sent).toEqual(['sz,1003,900', 'sz,1606,1440']);
	env.window.innerWidth = 0;
	env.window.dispatchEvent(new Event('resize'));
	await Bun.sleep(300);
	for (const r of [device, server, number]) {
		r.setup({ scale: 1.5 });
		expect(r.sent).toHaveLength(r === device ? 2 : 1);
		r.dispose();
	}
	expect(env.window.active.size).toBe(0);
});

test('observations and window changes settle once and disposal cancels a send', async () => {
	FakeResizeObserver.supportDeviceBox();
	const resize = start('device');
	const observer = FakeResizeObserver.all[0];
	observer.fire({ inlineSize: 1279, blockSize: 720 });
	expect(resize.sent).toEqual(['sz,1280,720']);
	await Bun.sleep(300);
	resize.setup({ scale: 1.5 });
	observer.fire({ inlineSize: 1279, blockSize: 720 });
	await Bun.sleep(300);
	expect(resize.sent).toEqual(['sz,1280,720', 'sz,1279,720']);
	env.window.innerWidth = 900;
	env.window.dispatchEvent(new Event('resize'));
	await Bun.sleep(300);
	expect(resize.sent.at(-1)).toBe('sz,900,720');
	env.window.innerWidth = 800;
	env.window.dispatchEvent(new Event('resize'));
	resize.dispose();
	await Bun.sleep(300);
	expect(resize.sent).toHaveLength(3);
	expect(observer.disconnected).toBe(true);
});

test('repeated hellos ask nothing, a new connection asks again', () => {
	const r = start('device');
	expect(r.sent).toEqual(['sz,1280,720']);
	r.setup({ scale: 1.5 });
	expect(r.sent).toHaveLength(1);
	r.reopened();
	expect(r.sent).toEqual(['sz,1280,720', 'sz,1280,720']);
	r.dispose();
});

test('without device pixels, a ratio change alone keeps the padding out', () => {
	const el = container(820, 620);
	el.padding = 10;
	env.window.innerWidth = 820;
	env.window.innerHeight = 620;
	const box = deviceBox(el as never, viewport, () => {});
	FakeResizeObserver.all[0].fire();
	env.window.devicePixelRatio = 2;
	expect(box.size()).toEqual({ w: 1600, h: 1200 });
	box.dispose();
});
