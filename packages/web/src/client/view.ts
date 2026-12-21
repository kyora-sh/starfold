// The fitted desktop's size, the 1:1 view's scrolling, and the pixel ratio both depend on.
import { listeners } from './listeners';

export type ViewMode = 'fit' | '1:1';

export interface Size {
	w: number;
	h: number;
}

/**
 * The relative error of a size that should be a whole number of device pixels: browsers work
 * out a zoomed page's ratio in single precision (1.8 is 1.7999999523).
 */
const EPS = 1e-6;

/** The size of `el` in whole device pixels: measured where the browser can (not in Safari), else worked out from `css`. */
export function deviceBox(
	el: HTMLElement,
	css: () => Size,
	onChange: () => void
) {
	let observed: ResizeObserverSize | undefined;
	let observer: ResizeObserver | undefined;
	if (
		typeof ResizeObserver !== 'undefined' &&
		typeof ResizeObserverEntry !== 'undefined' &&
		'devicePixelContentBoxSize' in ResizeObserverEntry.prototype
	) {
		observer = new ResizeObserver((entries) => {
			observed = entries[entries.length - 1].devicePixelContentBoxSize[0];
			onChange();
		});
		observer.observe(el, { box: 'device-pixel-content-box' });
	}

	// allow for rounded CSS pixels, but ignore stale measurements and padding
	function size(): Size {
		const port = css();
		const dpr = window.devicePixelRatio || 1;
		const w = port.w * dpr;
		const h = port.h * dpr;
		const tolerance = Math.max(1, dpr);
		if (
			observed &&
			w &&
			h &&
			Math.abs(observed.inlineSize - w) <= tolerance &&
			Math.abs(observed.blockSize - h) <= tolerance
		)
			return { w: observed.inlineSize, h: observed.blockSize };
		return { w: Math.floor(w + EPS), h: Math.floor(h + EPS) };
	}

	return { size, dispose: () => observer?.disconnect() };
}

/** Smaller than the viewport by no more than a server's rounding: widths to 8, heights to 2. */
export function fitsOneToOne(desk: Size, dev: Size): boolean {
	return (
		dev.w >= desk.w &&
		dev.h >= desk.h &&
		(dev.w < desk.w + 8 || dev.h < desk.h + 2)
	);
}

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
	contain: boolean,
	dev?: Size
): number {
	if (dev && fitsOneToOne(desk, dev)) return desk.h;
	const fit = (Math.min(port.w / desk.w, port.h / desk.h) || 1) * desk.h * dpr;
	if (Math.abs(fit / (2 * desk.h) - 1) < EPS) return 2 * desk.h;
	const snapped = Math.floor(fit / q) * q;
	return contain && snapped < q ? fit : Math.max(q, snapped);
}

const snap = (v: number, dpr: number) => Math.round(v * dpr) / dpr;

function place(surface: HTMLElement, origin: HTMLElement, dpr: number) {
	const { left, top } = origin.getBoundingClientRect();
	surface.style.left = `${snap(left, dpr) - left}px`;
	surface.style.top = `${snap(top, dpr) - top}px`;
}

/** Puts a surface shown 1:1 in fit on a whole device pixel: centring can leave it between two. */
export function alignFit(surface: HTMLElement, dpr: number, actual: boolean) {
	surface.style.left = surface.style.top = '';
	if (actual) place(surface, surface, dpr);
}

// styled scroll bars stay shown in Chromium and Safari, where overlay ones hide until a scroll
const BARS = `[data-starfold-port]::-webkit-scrollbar{width:12px;height:12px}
[data-starfold-port]::-webkit-scrollbar-thumb{background:#8888;background-clip:padding-box;border:3px solid #0000;border-radius:6px}
[data-starfold-port]::-webkit-scrollbar-track,[data-starfold-port]::-webkit-scrollbar-corner{background:#0000}`;

/**
 * The 1:1 view's scroll port: in 1:1 it takes the surface's place and holds it, in fit the
 * surface is back where it was.
 */
export function setupScroll(surface: HTMLElement) {
	const port = document.createElement('div');
	port.setAttribute('data-starfold-port', '');
	Object.assign(port.style, {
		display: 'block',
		overflow: 'auto',
		width: '100%',
		height: '100%',
		direction: 'ltr',
		touchAction: 'none',
	});
	const bars = document.createElement('style');
	bars.textContent = BARS;
	port.append(bars);
	const ls = listeners();
	let timer: ReturnType<typeof setTimeout> | undefined;

	function settle() {
		const dpr = window.devicePixelRatio;
		const x = snap(port.scrollLeft, dpr);
		const y = snap(port.scrollTop, dpr);
		if (port.scrollLeft !== x) port.scrollLeft = x;
		if (port.scrollTop !== y) port.scrollTop = y;
	}

	ls.on<WheelEvent>(
		port,
		'wheel',
		(e) => {
			e.preventDefault();
			if (!e.altKey) return;
			const k =
				e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? port.clientHeight : 1;
			const sideways = e.shiftKey && !e.deltaX;
			port.scrollBy(
				(sideways ? e.deltaY : e.deltaX) * k,
				sideways ? 0 : e.deltaY * k
			);
		},
		{ passive: false }
	);
	if ('onscrollend' in port) ls.on(port, 'scrollend', settle);
	else
		ls.on(port, 'scroll', () => {
			clearTimeout(timer);
			timer = setTimeout(settle, 100);
		});

	function setMode(mode: ViewMode) {
		clearTimeout(timer);
		if (mode === 'fit') {
			if (port.isConnected) port.replaceWith(surface);
		} else if (surface.parentElement && surface.parentElement !== port) {
			surface.replaceWith(port);
			port.append(surface);
		}
		port.scrollLeft = port.scrollTop = 0;
		surface.style.left = surface.style.top = '';
	}

	// the port's origin stays put even when the surface has scrolled
	function align(dpr: number) {
		place(surface, port, dpr);
		settle();
	}

	function dispose() {
		clearTimeout(timer);
		ls.off();
		port.remove();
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
