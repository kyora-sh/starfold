import { describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';

const wasm = readFileSync(new URL('../dav1d/dav1d.wasm', import.meta.url));
const ivf = readFileSync(
	new URL('../../../bench/tests/fixtures/av1-640x360.ivf', import.meta.url)
);

describe('dav1d.wasm', () => {
	// src/dav1d/index.ts provides only clock_time_get: any other import fails to link in the browser
	test('imports only what the loader provides', () => {
		expect(WebAssembly.Module.imports(new WebAssembly.Module(wasm))).toEqual([
			{
				module: 'wasi_snapshot_preview1',
				name: 'clock_time_get',
				kind: 'function',
			},
		]);
	});

	test('decodes every frame of the committed fixture', async () => {
		let memory: WebAssembly.Memory | undefined;
		const { instance } = await WebAssembly.instantiate(wasm, {
			wasi_snapshot_preview1: {
				clock_time_get: (_id: number, _precision: bigint, out: number) => {
					new DataView(memory!.buffer).setBigUint64(out, 0n, true);
					return 0;
				},
			},
		});
		const x = instance.exports as Record<string, Function> & {
			memory: WebAssembly.Memory;
		};
		memory = x.memory;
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
});
