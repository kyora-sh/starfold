// dav1d.js: the AV1 fallback, loaded by the worker only when it is selected. Runs
// dav1d.wasm (packages/web/dav1d) single-threaded, one decoder per stripe.
import type {
	Dav1d,
	Dav1dBundle,
	DecoderSink,
	Picture,
	StripeDecoder,
} from '../decoders';
import { YuvRenderer } from './yuv';

declare const self: DedicatedWorkerGlobalScope & { starfoldDav1d: Dav1dBundle };

interface Exports {
	memory: WebAssembly.Memory;
	_initialize(): void;
	sf_alloc(n: number): number;
	sf_open(): number;
	sf_close(ctx: number): void;
	sf_decode(ctx: number, buf: number, len: number, err: number): number;
	sf_release(pic: number): void;
}

/** One instance of dav1d.wasm. A throw leaves its stack pointer lowered and keeps the memory of
 * the call, so nothing calls into it after that, and the next decoder gets a new instance. */
interface Wasm {
	x: Exports;
	err: number;
	threw: boolean;
}

/** Fields of shim.c's Picture, as 32-bit words. */
const enum F {
	Width,
	Height,
	StrideY,
	StrideUV,
	Y,
	U,
	V,
	Matrix,
	FullRange,
	Count,
}

class YuvPicture implements Picture {
	constructor(
		private readonly wasm: Wasm,
		private readonly r: YuvRenderer,
		private pic: number,
		readonly timestamp: number
	) {}
	draw(
		ctx: OffscreenCanvasRenderingContext2D,
		y: number,
		w: number,
		h: number
	) {
		if (!this.pic) return;
		const { buffer } = this.wasm.x.memory;
		const f = new Uint32Array(buffer, this.pic, F.Count);
		this.r.draw(
			ctx,
			{
				heap: new Uint8Array(buffer),
				strideY: f[F.StrideY],
				strideUV: f[F.StrideUV],
				y: f[F.Y],
				u: f[F.U],
				v: f[F.V],
				matrix: f[F.Matrix],
				fullRange: f[F.FullRange] !== 0,
			},
			y,
			Math.min(w, f[F.Width]),
			Math.min(h, f[F.Height])
		);
	}
	close() {
		const { pic, wasm } = this;
		this.pic = 0;
		if (pic && !wasm.threw)
			try {
				wasm.x.sf_release(pic);
			} catch {}
	}
}

class Dav1dDecoder implements StripeDecoder {
	readonly implementation = 'dav1d-wasm';
	readonly queued = 0;
	private ctx: number;
	constructor(
		private readonly wasm: Wasm,
		private readonly r: YuvRenderer,
		private readonly sink: DecoderSink
	) {
		this.ctx = wasm.x.sf_open();
		if (!this.ctx) throw new Error('dav1d: no decoder');
	}
	decode(data: Uint8Array, _key: boolean, timestamp: number) {
		const { x, err, threw } = this.wasm;
		if (!this.ctx || threw) throw new Error('dav1d: decoder closed');
		const buf = x.sf_alloc(data.length);
		if (!buf) return this.fail('out of memory');
		new Uint8Array(x.memory.buffer, buf, data.length).set(data);
		const pic = x.sf_decode(this.ctx, buf, data.length, err);
		const code = new Int32Array(x.memory.buffer, err, 1)[0];
		if (pic)
			this.sink.output(new YuvPicture(this.wasm, this.r, pic, timestamp));
		else if (code) this.fail(`decode error ${code}`);
		else this.sink.none(timestamp);
	}
	private fail(s: string) {
		const sink = this.sink;
		queueMicrotask(() => sink.error(new Error(`dav1d: ${s}`)));
	}
	close() {
		const { ctx, wasm } = this;
		this.ctx = 0;
		if (ctx && !wasm.threw)
			try {
				wasm.x.sf_close(ctx);
			} catch {}
	}
}

/** Initializes an instance; each of its functions marks it when it throws. */
function start(instance: WebAssembly.Instance): Wasm {
	const marking =
		(f: (...a: number[]) => number) =>
		(...a: number[]) => {
			try {
				return f(...a);
			} catch (e) {
				wasm.threw = true;
				throw e;
			}
		};
	const x = Object.fromEntries(
		Object.entries(instance.exports).map(([name, f]) => [
			name,
			typeof f === 'function' ? marking(f as never) : f,
		])
	) as unknown as Exports;
	const wasm: Wasm = { x, err: 0, threw: false };
	x['_initialize']();
	wasm.err = x.sf_alloc(4);
	const probe = x.sf_open();
	if (!wasm.err || !probe) throw new Error('dav1d: initialization failed');
	x.sf_close(probe);
	return wasm;
}

async function load(wasmUrl: string): Promise<Dav1d> {
	// wasi-libc's thread waits import it; with one thread nothing could end a wait
	const imports = {
		wasi_snapshot_preview1: {
			poll_oneoff: () => {
				throw new Error('dav1d: waited on a thread');
			},
		},
	};
	const { module, instance } = await WebAssembly.instantiateStreaming(
		fetch(wasmUrl, { credentials: 'same-origin' }),
		imports
	);
	let wasm = start(instance);
	const r = new YuvRenderer();
	return {
		renderer: r.backend,
		open: (sink) => {
			if (wasm.threw) wasm = start(new WebAssembly.Instance(module, imports));
			return new Dav1dDecoder(wasm, r, sink);
		},
	};
}

self.starfoldDav1d = { load };
