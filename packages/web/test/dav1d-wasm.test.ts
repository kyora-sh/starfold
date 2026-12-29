import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import type { Dav1dBundle, DecoderSink, Picture } from '../src/decoders';
import '../src/dav1d/index';

const wasm = readFileSync(new URL('../dav1d/dav1d.wasm', import.meta.url));
const ivf = readFileSync(
	new URL('../../../bench/tests/fixtures/av1-640x360.ivf', import.meta.url)
);

type Exports = Record<string, (...a: number[]) => number>;

/** The page's own loader on the committed file, with some of the first instance's exports changed. */
async function loaded(change: (x: Exports) => Exports = () => ({})) {
	const { fetch } = globalThis;
	const { instantiateStreaming } = WebAssembly;
	globalThis.fetch = (async () => new Response(wasm)) as never;
	WebAssembly.instantiateStreaming = async (_source, imports) => {
		const module = new WebAssembly.Module(wasm);
		const { exports } = new WebAssembly.Instance(module, imports);
		return {
			module,
			instance: {
				exports: { ...exports, ...change(exports as Exports) },
			} as never,
		};
	};
	try {
		const { starfoldDav1d } = globalThis as unknown as {
			starfoldDav1d: Dav1dBundle;
		};
		return await starfoldDav1d.load('dav1d.wasm');
	} finally {
		globalThis.fetch = fetch;
		WebAssembly.instantiateStreaming = instantiateStreaming;
	}
}
const start = ivf.readUInt16LE(6) + 12;
const first = ivf.subarray(start, start + ivf.readUInt32LE(start - 12));

describe('dav1d.wasm', () => {
	// src/dav1d/index.ts provides only poll_oneoff: any other import fails to link in the browser
	test('imports only what the loader provides', () => {
		expect(WebAssembly.Module.imports(new WebAssembly.Module(wasm))).toEqual([
			{
				module: 'wasi_snapshot_preview1',
				name: 'poll_oneoff',
				kind: 'function',
			},
		]);
	});

	test('decodes every frame of the committed fixture', async () => {
		const { instance } = await WebAssembly.instantiate(wasm, {
			wasi_snapshot_preview1: {
				poll_oneoff: () => {
					throw new Error('waited on a thread');
				},
			},
		});
		const x = instance.exports as Record<string, Function> & {
			memory: WebAssembly.Memory;
		};
		const { memory } = x;
		x['_initialize']();
		const err = x.sf_alloc(4);
		const ctx = x.sf_open();
		let frames = 0;
		let pictures = 0;
		for (let off = ivf.readUInt16LE(6); off + 12 <= ivf.length; frames++) {
			const size = ivf.readUInt32LE(off);
			const data = ivf.subarray(off + 12, off + 12 + size);
			off += 12 + size;
			const buf = x.sf_alloc(data.length);
			new Uint8Array(memory.buffer, buf, data.length).set(data);
			const pic = x.sf_decode(ctx, buf, data.length, err);
			expect(new Int32Array(memory.buffer, err, 1)[0]).toBe(0);
			if (!pic) continue;
			const [width, height] = new Uint32Array(memory.buffer, pic, 2);
			expect(`${width}x${height}`).toBe('640x360');
			pictures++;
			x.sf_release(pic);
		}
		x.sf_close(ctx);
		expect(frames).toBe(60);
		expect(pictures).toBe(60);
	});

	test('the loader links it and hands out a picture', async () => {
		const seen: unknown[] = [];
		const decoder = (await loaded()).open({
			output: (pic) => {
				seen.push(pic.timestamp);
				pic.close();
			},
			none: () => seen.push('none'),
			error: (e) => seen.push(e),
		} as DecoderSink);
		decoder.decode(first, true, 7);
		decoder.close();
		await Promise.resolve();
		expect(seen).toEqual([7]);
	});

	test('after a throw nothing calls into that instance, and the next decoder has a new one', async () => {
		const calls: string[] = [];
		const seen: Picture[] = [];
		const sink = { output: (pic) => seen.push(pic) } as DecoderSink;
		let fails = false;
		const dav1d = await loaded((x) => ({
			sf_decode: (...a) => {
				if (fails) throw new Error('waited on a thread');
				return x.sf_decode(...a);
			},
			sf_close: () => calls.push('close'),
			sf_release: () => calls.push('release'),
		}));
		calls.length = 0;
		const [decoder, other] = [dav1d.open(sink), dav1d.open(sink)];
		decoder.decode(first, true, 7);
		fails = true;
		expect(() => decoder.decode(first, true, 8)).toThrow('waited on a thread');
		for (const d of [decoder, other]) {
			expect(() => d.decode(first, true, 9)).toThrow('decoder closed');
			d.close();
		}
		seen[0].close();
		expect(calls).toEqual([]);
		const next = dav1d.open(sink);
		next.decode(first, true, 10);
		expect(seen.map((pic) => pic.timestamp)).toEqual([7, 10]);
		seen[1].close();
		next.close();
		expect(calls).toEqual([]);
	});

	for (const name of ['sf_open', 'sf_close', 'sf_release'])
		test(`a throw from ${name} ends that instance too`, async () => {
			const seen: number[] = [];
			const sink = {
				output: (pic) => {
					seen.push(pic.timestamp);
					pic.close();
				},
			} as DecoderSink;
			let fails = false;
			const dav1d = await loaded((x) => ({
				[name]: (...a) => {
					if (fails) throw new Error('waited on a thread');
					return x[name](...a);
				},
			}));
			const decoder = dav1d.open(sink);
			fails = true;
			if (name === 'sf_open')
				expect(() => dav1d.open(sink)).toThrow('waited on a thread');
			if (name === 'sf_release') decoder.decode(first, true, 7);
			decoder.close();
			seen.length = 0;
			const next = dav1d.open(sink);
			next.decode(first, true, 8);
			next.decode(first, true, 9);
			next.close();
			expect(seen).toEqual([8, 9]);
		});
});
