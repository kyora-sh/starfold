// Presenting decoded frames and fitting the desktop to the window.
import type { Stripe, StripeFrame } from '../protocol';
import type { App } from './app';
import { fitHeight, setupScroll } from './view';
import type { ViewMode } from './view';

interface StripeOut {
	video: HTMLVideoElement;
	gen: MediaStreamTrackGenerator;
	writer: WritableStreamDefaultWriter<VideoFrame>;
	/** A write is in flight, or the <video> isn't on the track yet. */
	busy: boolean;
	next: VideoFrame | null;
}

/**
 * Prefer handing decoded frames to a <video> via MediaStreamTrackGenerator: the
 * compositor scans YUV out directly instead of rasterizing into a 2D canvas. One
 * <video> per encoded stripe, stacked; the worker hands over every stripe of a frame
 * in one message so they are written to their tracks together.
 */
// At most one write in flight per track; a newer frame replaces a waiting one.
function write(o: StripeOut, frame: VideoFrame) {
	if (o.busy) {
		o.next?.close();
		o.next = frame;
		return;
	}
	o.busy = true;
	o.writer
		.write(frame)
		.catch(() => {})
		.finally(() => free(o));
}

/** the track takes a frame again: the waiting one, if any, goes now. */
function free(o: StripeOut) {
	o.busy = false;
	const next = o.next;
	if (next) {
		o.next = null;
		write(o, next);
	}
}

const gcd = (a: number, b: number): number => (b ? gcd(b, a % b) : a);

export function createVideo(
	app: App,
	canvas: HTMLCanvasElement,
	useVideo: boolean,
	onLayout: () => void,
	onFirstPaint: () => void,
	/** The CSS pixels the desktop is fitted into: the window, unless embedded. */
	viewport: () => { w: number; h: number } = () => ({
		w: window.innerWidth,
		h: window.innerHeight,
	}),
	/** Inline styles for each stripe <video>; the served page styles `.stripe` in its CSS. */
	stripeStyle: Partial<Record<keyof CSSStyleDeclaration, string>> = {},
	/**
	 * Never larger than the viewport (embedded): when even the smallest seam-free height
	 * doesn't fit, the picture fits exactly instead.
	 */
	contain = false
) {
	const scroll = setupScroll(app.surface);
	scroll.setMode(app.view.mode);
	let outs: StripeOut[] = [];
	let stripes: Stripe[] = [[0, 1]];
	/** Waiting for the first presented frame of a stripe <video> (re-armed if it is removed first). */
	let armed = false;
	let painted = false;
	/** Enlarged exactly twice, every desktop pixel stays a sharp square; else the browser smooths. */
	let rendering = '';
	/** The pending first-paint callback, for dispose(). */
	let paintWait: { v: HTMLVideoElement; id: number; frame: boolean } | null =
		null;
	/** Where the worker presents: <video> stripes, or the canvas (always for dav1d-wasm). */
	let surface: 'video' | 'canvas' = useVideo ? 'video' : 'canvas';
	const show = () => {
		canvas.style.display = surface === 'canvas' ? '' : 'none';
		for (const o of outs)
			o.video.style.display = surface === 'video' ? '' : 'none';
	};
	show();

	/** Drops the stripes. A <video> without data delays the page's load event until it has
	 * some, even once removed, so each source is detached first. */
	function clear() {
		for (const o of outs) {
			o.video.srcObject = null;
			o.gen.stop();
			o.next?.close();
			o.next = null;
			o.video.remove();
		}
		outs = [];
		armed = false;
	}

	function build(list: Stripe[]) {
		stripes = list;
		clear();
	}

	/**
	 * the stripes' <video>s, made with their first frames so none ever waits for data. a
	 * <video> takes up its track only once it loads, and a frame written before that is lost;
	 * on a still screen no other may come, so the first one waits for `loadstart`.
	 */
	function open() {
		for (const [y, h] of stripes) {
			const gen = new MediaStreamTrackGenerator({ kind: 'video' });
			const video = document.createElement('video');
			video.className = 'stripe';
			Object.assign(video.style, stripeStyle);
			video.style.imageRendering = rendering;
			video.muted = true;
			video.autoplay = true;
			video.playsInline = true;
			video.disablePictureInPicture = true;
			video.style.top = `${(y / app.desk.h) * 100}%`;
			video.style.height = `${(h / app.desk.h) * 100}%`;
			const o: StripeOut = {
				video,
				gen,
				writer: gen.writable.getWriter(),
				busy: true,
				next: null,
			};
			video.addEventListener('loadstart', () => free(o), { once: true });
			video.srcObject = new MediaStream([gen]);
			app.surface.appendChild(video);
			video.play().catch(() => {});
			outs.push(o);
		}
	}

	function present(parts: StripeFrame[]) {
		if (!useVideo) {
			for (const p of parts) p.frame.close();
			return;
		}
		if (!outs.length) open();
		if (!painted && !armed && outs[0] && parts.length) {
			armed = true;
			const v = outs[0].video;
			const done = () => {
				if (!v.isConnected) return;
				painted = true;
				onFirstPaint();
			};
			if ('requestVideoFrameCallback' in v)
				paintWait = { v, id: v.requestVideoFrameCallback(done), frame: false };
			else paintWait = { v, id: requestAnimationFrame(done), frame: true };
		}
		for (const p of parts) {
			const o = outs[p.i];
			if (o) write(o, p.frame);
			else p.frame.close();
		}
	}

	function setSurface(s: 'video' | 'canvas') {
		surface = useVideo ? s : 'canvas';
		if (surface === 'canvas') clear();
		show();
	}

	function layout() {
		const { desk, surface: el, view } = app;
		if (!desk.w) return;
		const dpr = window.devicePixelRatio || 1;
		if (view.mode === 'fit') {
			const q = desk.h / stripes.reduce((g, [y]) => gcd(g, y), desk.h);
			const devH = fitHeight(desk, viewport(), dpr, q, contain);
			view.scale = devH / dpr / desk.h;
			el.style.width = `${desk.w * view.scale}px`;
			el.style.height = `${desk.h * view.scale}px`;
			rendering = devH === 2 * desk.h ? 'pixelated' : '';
		} else {
			view.scale = 1 / dpr;
			el.style.width = `${desk.w / dpr}px`;
			el.style.height = `${desk.h / dpr}px`;
			rendering = '';
			scroll.align(dpr);
		}
		canvas.style.imageRendering = rendering;
		for (const o of outs) o.video.style.imageRendering = rendering;
		onLayout();
	}

	function setMode(mode: ViewMode) {
		if (app.view.mode === mode) return false;
		app.view.mode = mode;
		scroll.setMode(mode);
		layout();
		return true;
	}

	/** Drops the stripes and a pending first-paint callback (embedded: on unmount). */
	function dispose() {
		scroll.dispose();
		if (paintWait?.frame) cancelAnimationFrame(paintWait.id);
		else if (paintWait) paintWait.v.cancelVideoFrameCallback(paintWait.id);
		paintWait = null;
		clear();
	}

	return { build, present, layout, setMode, setSurface, dispose };
}
