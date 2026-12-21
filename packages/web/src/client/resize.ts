// Dynamic resolution: ask the server for a desktop that matches this window (or, embedded,
// the container), so it is shown 1:1 instead of being scaled. Sent on connect and, debounced,
// when the size or the pixel ratio changes. An embed's onViewport hears of the same changes.
import type { Viewport } from '../embed/types';
import { cmd } from '../protocol';
import type { App } from './app';
import { deviceBox, onDprChange } from './view';
import type { Size } from './view';

const DEBOUNCE_MS = 250;

export function createResize(
	app: Pick<App, 'send'>,
	el: HTMLElement,
	viewport: () => Size,
	layout: () => void,
	override: string | null,
	onViewport?: (viewport: Viewport) => void
) {
	const box = deviceBox(el, viewport, changed);
	const unwatch = onDprChange(changed);
	const numeric = Number(override);
	let scale = 0;
	let last = '';
	let reported = '';
	let pending = '';
	let timer: ReturnType<typeof setTimeout> | undefined;

	function send() {
		if (!scale) return;
		const s = numeric > 0 ? numeric : scale;
		const { w, h } =
			override === 'device'
				? box.size()
				: {
						w: Math.round(window.innerWidth * s),
						h: Math.round(window.innerHeight * s),
					};
		const key = `${w},${h}`;
		if (!w || !h || key === last) return;
		last = key;
		app.send(cmd.resize(w, h));
	}

	// a hello also follows every resize: asking again then would have two viewers take turns forever
	function setup(cfg: { scale: number } | undefined) {
		const next = cfg?.scale ?? 0;
		if (next === scale) return;
		scale = next;
		if (!scale) last = '';
		else send();
	}

	function report() {
		if (!onViewport) return;
		const { w, h } = box.size();
		const devicePixelRatio = window.devicePixelRatio;
		const key = `${w},${h},${devicePixelRatio}`;
		if (!w || !h || key === reported) return;
		reported = key;
		onViewport({ width: w, height: h, devicePixelRatio });
	}

	function schedule() {
		if (!scale && !onViewport) return;
		const { w, h } =
			override === 'device' || onViewport ? box.size() : viewport();
		const key = `${w},${h},${window.devicePixelRatio}`;
		if (key === pending) return;
		pending = key;
		clearTimeout(timer);
		timer = setTimeout(
			() => {
				pending = '';
				send();
				report();
			},
			onViewport && !reported ? 0 : DEBOUNCE_MS
		);
	}

	function changed() {
		layout();
		schedule();
	}

	function dispose() {
		clearTimeout(timer);
		window.removeEventListener('resize', schedule);
		unwatch();
		box.dispose();
	}

	window.addEventListener('resize', schedule);
	return { setup, size: box.size, changed, dispose };
}
