// How the desktop is shown: fitted to the viewport, or 1:1 (one desktop pixel on one
// device pixel) with the parts that don't fit reached by panning.
import type { App } from './app';

export type ViewMode = 'fit' | '1:1';

type Point = { clientX: number; clientY: number };

interface Size {
	w: number;
	h: number;
}

/**
 * The relative error of a size that should be a whole number of device pixels: browsers work
 * out a zoomed page's ratio in single precision (1.8 is 1.7999999523).
 */
const EPS = 1e-6;

/** Width (CSS px) of the band along the surface's edges where the pointer pans. */
const EDGE = 24;
/** Panning speed at the very edge, in CSS px per second. */
const EDGE_SPEED = 1600;
/** How long the pointer has to stay in the band first, so passing through or a quick click pans nothing. */
const EDGE_DWELL_MS = 200;

/**
 * The height in device pixels of a desktop fitted into `port` (CSS px). `q` is the smallest
 * height, and the step, at which every stripe boundary lands on a whole device pixel;
 * otherwise the stacked stripe layers show hairline seams. With `contain` the picture is
 * never larger than the viewport.
 */
export function fitHeight(
	desk: Size,
	port: Size,
	dpr: number,
	q: number,
	contain: boolean
): number {
	const fit = (Math.min(port.w / desk.w, port.h / desk.h) || 1) * desk.h * dpr;
	if (Math.abs(fit / (2 * desk.h) - 1) < EPS) return 2 * desk.h;
	const snapped = Math.floor(fit / q) * q;
	return contain && snapped < q ? fit : Math.max(q, snapped);
}

/** The part of the desktop that `port` (CSS px) has room for at 1:1, in pixels. */
export function cropSize(desk: Size, port: Size, dpr: number): Size {
	return {
		w: Math.min(desk.w, Math.floor(port.w * dpr * (1 + EPS))),
		h: Math.min(desk.h, Math.floor(port.h * dpr * (1 + EPS))),
	};
}

/** -1 to 1: how deep `p` is in the band at the start or the end of a side. */
function depth(p: number, length: number): number {
	const band = Math.min(EDGE, length / 4);
	if (p < band) return Math.max(-1, p / band - 1);
	return Math.max(0, Math.min(1, (p - length) / band + 1));
}

/**
 * Pans while the pointer stays near an edge with more of the desktop behind it, faster the
 * closer it is. `panBy` moves the view and says whether it moved; `moved` then reports the
 * pointer again, since another part of the desktop is under it.
 */
export function createEdgePan(
	app: App,
	panBy: (dx: number, dy: number) => boolean,
	moved: (p: Point) => void
) {
	let at: Point | null = null;
	let frame = 0;
	let last = 0;
	/** Per axis, the edge the pointer is at (-1, 0 or 1) and since when. */
	const held = [
		{ edge: 0, since: 0 },
		{ edge: 0, since: 0 },
	];

	/** The speed on one axis (-1 to 1): 0 until the pointer has stayed at that edge. */
	function speed(axis: number, d: number, pos: number, max: number, t: number) {
		const h = held[axis];
		const edge = d < 0 && pos > 0 ? -1 : d > 0 && pos < max ? 1 : 0;
		if (edge !== h.edge) {
			h.edge = edge;
			h.since = t;
		}
		return edge && t - h.since >= EDGE_DWELL_MS ? d * Math.abs(d) : 0;
	}

	function step(t: number) {
		frame = 0;
		const r = app.surface.getBoundingClientRect();
		if (!at || !r.width || !r.height) return stop();
		const { x, y, w, h } = app.view;
		const k = (EDGE_SPEED * Math.min(50, last ? t - last : 0)) / 1000;
		last = t;
		const dx = depth(at.clientX - r.left, r.width);
		const dy = depth(at.clientY - r.top, r.height);
		const vx = speed(0, dx, x, app.desk.w - w, t);
		const vy = speed(1, dy, y, app.desk.h - h, t);
		if (!held[0].edge && !held[1].edge) return stop();
		if ((vx || vy) && panBy(vx * k, vy * k)) moved(at);
		frame = requestAnimationFrame(step);
	}

	function stop() {
		at = null;
		last = held[0].edge = held[1].edge = 0;
		if (frame) cancelAnimationFrame(frame);
		frame = 0;
	}

	return {
		to(p: Point) {
			if (app.view.mode === 'fit') return stop();
			at = { clientX: p.clientX, clientY: p.clientY };
			if (!frame) frame = requestAnimationFrame(step);
		},
		stop,
	};
}

/**
 * Calls `fn` when devicePixelRatio changes (zoom, or a move to another screen). A zoom in
 * Safari changes no media query (WebKit bug 317839), only the window's size.
 */
export function onDprChange(fn: () => void): () => void {
	let ratio = window.devicePixelRatio;
	let query: MediaQueryList;
	const watch = () => {
		query = matchMedia(`(resolution: ${ratio}dppx)`);
		query.addEventListener('change', changed);
	};
	const changed = () => {
		if (window.devicePixelRatio === ratio) return;
		ratio = window.devicePixelRatio;
		query.removeEventListener('change', changed);
		watch();
		fn();
	};
	watch();
	window.addEventListener('resize', changed);
	return () => {
		query.removeEventListener('change', changed);
		window.removeEventListener('resize', changed);
	};
}
