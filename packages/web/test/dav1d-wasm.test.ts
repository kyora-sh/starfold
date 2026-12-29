import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import type { Dav1dBundle, DecoderSink } from '../src/decoders';
import '../src/dav1d/index';

const wasm = readFileSync(new URL('../dav1d/dav1d.wasm', import.meta.url));
const ivf = readFileSync(
	new URL('../../../bench/tests/fixtures/av1-640x360.ivf', import.meta.url)
);

/** The page's own loader on the committed file, `change` applied to what the wasm exports. */
async function loaded(change: Record<string, Function> = {}) {
	const { fetch } = globalThis;
	const { instantiateStreaming } = WebAssembly;
	globalThis.fetch = (async () => new Response(wasm)) as never;
	WebAssembly.instantiateStreaming = async (_source, imports) => {
		const module = new WebAssembly.Module(wasm);
		const { exports } = new WebAssembly.Instance(module, imports);
		return {
			module,
			instance: { exports: { ...exports, ...change } } as never,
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

	test('a context that threw is not touched again', async () => {
		const calls: string[] = [];
		const dav1d = await loaded({
			sf_decode: () => {
				calls.push('decode');
				throw new Error('waited on a thread');
			},
			sf_close: () => calls.push('close'),
		});
		calls.length = 0;
		const decoder = dav1d.open({} as DecoderSink);
		expect(() => decoder.decode(first, true, 7)).toThrow('waited on a thread');
		expect(() => decoder.decode(first, true, 8)).toThrow('decoder closed');
		decoder.close();
		expect(calls).toEqual(['decode']);
	});
});
