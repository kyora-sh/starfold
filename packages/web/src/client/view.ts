// The fitted desktop's size, and the pixel ratio it depends on.

interface Size {
	w: number;
	h: number;
}

/**
 * The relative error of a size that should be a whole number of device pixels: browsers work
 * out a zoomed page's ratio in single precision (1.8 is 1.7999999523).
 */
const EPS = 1e-6;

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
