// The fitted desktop's size, the 1:1 view's scrolling, and the pixel ratio both depend on.
import { listeners } from './listeners';

export type ViewMode = 'fit' | '1:1';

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

const snap = (v: number, dpr: number) => Math.round(v * dpr) / dpr;

export function setupScroll(surface: HTMLElement) {
	const port = surface.parentElement!;
	const ls = listeners();
	let timer: ReturnType<typeof setTimeout> | undefined;

	function settle() {
		const dpr = window.devicePixelRatio;
		const x = snap(port.scrollLeft, dpr);
		const y = snap(port.scrollTop, dpr);
		if (port.scrollLeft !== x) port.scrollLeft = x;
		if (port.scrollTop !== y) port.scrollTop = y;
	}

	ls.on(port, 'wheel', (e) => e.preventDefault(), { passive: false });
	if ('onscrollend' in port) ls.on(port, 'scrollend', settle);
	else
		ls.on(port, 'scroll', () => {
			clearTimeout(timer);
			timer = setTimeout(settle, 100);
		});

	function setMode(mode: ViewMode) {
		clearTimeout(timer);
		const fit = mode === 'fit';
		Object.assign(port.style, {
			display: fit ? 'contents' : 'block',
			overflow: fit ? '' : 'auto',
			width: fit ? '' : '100%',
			height: fit ? '' : '100%',
			direction: fit ? '' : 'ltr',
			touchAction: fit ? '' : 'none',
		});
		port.scrollLeft = port.scrollTop = 0;
		surface.style.left = surface.style.top = '';
	}

	// the port's origin stays put even when the surface has scrolled
	function align(dpr: number) {
		const { left, top } = port.getBoundingClientRect();
		surface.style.left = `${snap(left, dpr) - left}px`;
		surface.style.top = `${snap(top, dpr) - top}px`;
		settle();
	}

	function dispose() {
		clearTimeout(timer);
		ls.off();
	}

	return { setMode, align, dispose };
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
