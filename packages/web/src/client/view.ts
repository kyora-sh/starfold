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

/**
 * The content size of `el` in whole device pixels: measured where the browser can (not in
 * Safari), else worked out. `css` is its size in rounded CSS pixels: a measurement counts only
 * while that is what it was then, and never beyond it.
 */
export function deviceBox(
	el: HTMLElement,
	css: () => Size,
	onChange: () => void
) {
	const exact =
		typeof ResizeObserverEntry !== 'undefined' &&
		'devicePixelContentBoxSize' in ResizeObserverEntry.prototype;
	let seen: { css: Size; rect: Size; dpr: number; box: Size } | undefined;
	const observer = new ResizeObserver((entries) => {
		const e = entries[entries.length - 1];
		const dpr = window.devicePixelRatio || 1;
		const [d] = exact ? e.devicePixelContentBoxSize : [];
		const { width: w, height: h } = e.contentRect;
		// an emulated pixel ratio is missing from the measured size
		const real =
			d &&
			Math.abs(d.inlineSize - w * dpr) <= 1 &&
			Math.abs(d.blockSize - h * dpr) <= 1;
		const box = real
			? { w: d.inlineSize, h: d.blockSize }
			: whole({ w, h }, dpr);
		seen = { css: css(), rect: { w, h }, dpr, box };
		onChange();
	});
	observer.observe(el, exact ? { box: 'device-pixel-content-box' } : undefined);

	function size(): Size {
		const port = css();
		const dpr = window.devicePixelRatio || 1;
		if (!seen || seen.css.w !== port.w || seen.css.h !== port.h)
			return whole(port, dpr);
		const box = seen.dpr === dpr ? seen.box : whole(seen.rect, dpr);
		const inside = box.w <= (port.w + 1) * dpr && box.h <= (port.h + 1) * dpr;
		return inside ? box : whole(port, dpr);
	}

	return { size, dispose: () => observer.disconnect() };
}

const whole = (css: Size, dpr: number): Size => ({
	w: Math.floor(css.w * dpr * (1 + EPS)),
	h: Math.floor(css.h * dpr * (1 + EPS)),
});

/**
 * The desktop is what a server makes of the viewport's size, on the side that limits the fit:
 * widths are rounded down to a multiple of 8, heights to an even number.
 */
export function fitsOneToOne(desk: Size, dev: Size): boolean {
	if (dev.w < desk.w || dev.h < desk.h) return false;
	return dev.w * desk.h <= dev.h * desk.w
		? dev.w - (dev.w % 8) === desk.w
		: dev.h - (dev.h % 2) === desk.h;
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
