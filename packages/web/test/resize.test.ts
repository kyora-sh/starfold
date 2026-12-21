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

test('deviceBox floors each measurement without device pixel observations', () => {
	env.window.devicePixelRatio = 1.25;
	env.window.innerWidth = 803;
	for (const entry of [undefined, { prototype: {} }]) {
		Object.assign(globalThis, { ResizeObserverEntry: entry });
		const box = deviceBox(container() as never, viewport, () => {});
		expect(box.size()).toEqual({ w: 1003, h: 900 });
		env.window.innerHeight = 401;
		expect(box.size()).toEqual({ w: 1003, h: 501 });
		env.window.innerHeight = 720;
		box.dispose();
	}
	FakeResizeObserver.supportDeviceBox();
	Reflect.deleteProperty(globalThis, 'ResizeObserver');
	const box = deviceBox(container() as never, viewport, () => {});
	expect(box.size()).toEqual({ w: 1003, h: 900 });
	expect(FakeResizeObserver.all).toHaveLength(0);
	box.dispose();
});

test('deviceBox trusts both observed sides together, within one CSS pixel', () => {
	FakeResizeObserver.supportDeviceBox();
	env.window.devicePixelRatio = 2;
	let changes = 0;
	const box = deviceBox(container() as never, viewport, () => changes++);
	const observer = FakeResizeObserver.all[0];
	expect(observer.box).toBe('device-pixel-content-box');
	observer.fire({ inlineSize: 2558, blockSize: 1441 });
	expect(box.size()).toEqual({ w: 2558, h: 1441 });
	env.window.innerWidth = 1281;
	expect(box.size()).toEqual({ w: 2562, h: 1440 });
	observer.fire({ inlineSize: 2561, blockSize: 1437 });
	expect(box.size()).toEqual({ w: 2562, h: 1440 });
	expect(changes).toBe(2);
	box.dispose();
	expect(observer.disconnected).toBe(true);
});

function start(override: string | null) {
	const sent: string[] = [];
	const resize = createResize(
		{ send: (s) => sent.push(s) },
		container() as never,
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
