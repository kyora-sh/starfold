// Presenting decoded frames and fitting the desktop to the window.
import type { Stripe, StripeFrame } from '../protocol';
import type { App } from './app';
import { cropSize, fitHeight } from './view';
import type { ViewMode } from './view';

interface StripeOut {
	video: HTMLVideoElement;
	gen: MediaStreamTrackGenerator;
	writer: WritableStreamDefaultWriter<VideoFrame>;
	writing: boolean;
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
	if (o.writing) {
		o.next?.close();
		o.next = frame;
		return;
	}
	o.writing = true;
	o.writer
		.write(frame)
		.catch(() => {})
		.finally(() => {
			o.writing = false;
			const next = o.next;
			if (next) {
				o.next = null;
				write(o, next);
			}
		});
}

const gcd = (a: number, b: number): number => (b ? gcd(b, a % b) : a);

export function createVideo(
	app: App,
	canvas: HTMLCanvasElement,
	useVideo: boolean,
	onLayout: () => void,
	onFirstPaint: () => void,
	/** The CSS pixels the desktop is shown in: the window, unless embedded. */
	viewport: (mode: ViewMode) => { w: number; h: number } = () => ({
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
	let outs: StripeOut[] = [];
	let stripes: Stripe[] = [[0, 1]];
	/** Waiting for the first presented frame of a stripe <video> (re-armed if it is removed first). */
	let armed = false;
	let painted = false;
	/** Enlarged exactly twice, every desktop pixel stays a sharp square; else the browser smooths. */
	let rendering = '';
	/** Where a 1:1 view is panned to, in pixels; the fractions of slow panning add up here. */
	const pan = { x: 0, y: 0 };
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

	/** Puts rows `y` to `y + h` of the desktop where the view shows them. */
	function place(e: HTMLElement, y: number, h: number) {
		const { desk, view } = app;
		const s = e.style;
		s.imageRendering = rendering;
		if (view.mode === 'fit') {
			s.left = '0';
			s.width = '100%';
			s.top = `${(y / desk.h) * 100}%`;
			s.height = `${(h / desk.h) * 100}%`;
			s.maxWidth = s.maxHeight = '';
		} else {
			s.left = `${-view.x * view.scale}px`;
			s.width = `${desk.w * view.scale}px`;
			s.top = `${(y - view.y) * view.scale}px`;
			s.height = `${h * view.scale}px`;
			// Larger than the surface: a host page's `video { max-width: 100% }` would squeeze it.
			s.maxWidth = s.maxHeight = 'none';
		}
	}

	function placeAll() {
		place(canvas, 0, app.desk.h);
		outs.forEach((o, i) => place(o.video, ...stripes[i]));
	}

	/** The stripes' <video>s, made with their first frames so none ever waits for data. */
	function open() {
		for (const [y, h] of stripes) {
			const gen = new MediaStreamTrackGenerator({ kind: 'video' });
			const video = document.createElement('video');
			video.className = 'stripe';
			Object.assign(video.style, stripeStyle);
			video.muted = true;
			video.autoplay = true;
			video.playsInline = true;
			video.disablePictureInPicture = true;
			place(video, y, h);
			video.srcObject = new MediaStream([gen]);
			app.surface.appendChild(video);
			video.play().catch(() => {});
			outs.push({
				video,
				gen,
				writer: gen.writable.getWriter(),
				writing: false,
				next: null,
			});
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
		const fit = view.mode === 'fit';
		if (fit) {
			const q = desk.h / stripes.reduce((g, [y]) => gcd(g, y), desk.h);
			const devH = fitHeight(desk, viewport('fit'), dpr, q, contain);
			view.scale = devH / dpr / desk.h;
			rendering = devH === 2 * desk.h ? 'pixelated' : '';
			Object.assign(view, desk);
		} else {
			view.scale = 1 / dpr;
			rendering = '';
			Object.assign(view, cropSize(desk, viewport('1:1'), dpr));
		}
		el.style.width = `${view.w * view.scale}px`;
		el.style.height = `${view.h * view.scale}px`;
		el.style.overflow = fit ? '' : 'hidden';
		el.style.flexShrink = fit ? '' : '0';
		// The picture is placed by `left`, which right-to-left pages ignore where `right` is set too.
		el.style.direction = fit ? '' : 'ltr';
		panTo(pan.x, pan.y);
		placeAll();
		onLayout();
	}

	/** Moves a 1:1 view, in pixels, as far as the desktop goes; false if it shows the same part. */
	function panTo(x: number, y: number): boolean {
		const { desk, view } = app;
		pan.x = Math.max(0, Math.min(desk.w - view.w, x));
		pan.y = Math.max(0, Math.min(desk.h - view.h, y));
		const from = [view.x, view.y];
		view.x = Math.round(pan.x);
		view.y = Math.round(pan.y);
		return view.x !== from[0] || view.y !== from[1];
	}

	/** Pans a 1:1 view by CSS pixels; false if it shows the same part as before. */
	function panBy(dx: number, dy: number): boolean {
		const { w, h, scale } = app.view;
		if (!w || !h || !panTo(pan.x + dx / scale, pan.y + dy / scale))
			return false;
		placeAll();
		return true;
	}

	/** False if the view is in this mode already. */
	function setMode(mode: ViewMode): boolean {
		if (mode === app.view.mode) return false;
		app.view.mode = mode;
		layout();
		return true;
	}

	/** Drops the stripes and a pending first-paint callback (embedded: on unmount). */
	function dispose() {
		if (paintWait?.frame) cancelAnimationFrame(paintWait.id);
		else if (paintWait) paintWait.v.cancelVideoFrameCallback(paintWait.id);
		paintWait = null;
		clear();
	}

	return { build, present, layout, panBy, setMode, setSurface, dispose };
}
