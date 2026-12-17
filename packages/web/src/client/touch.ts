// Touch: tap = click, drag = left-drag, long press = right click, two fingers =
// scroll (content follows the fingers), three fingers = pan a 1:1 view.
import { cmd } from '../protocol';
import type { App } from './app';

const SLOP = 10;
const LONG_PRESS = 550;
/** A tap this soon (GTK's and Qt's double-click time) and this close (CSS px) after
 * the last one clicks the same spot, so double-taps double-click even though the
 * finger lands a little off. */
const MULTI_TAP_MS = 400;
const MULTI_TAP_PX = 24;
/** ...and only this close on the desktop, so a scaled-down view doesn't merge taps on
 * targets that are distinct there. */
const MULTI_TAP_DESK_PX = 32;

interface Hooks {
	/**
	 * Move the remote pointer to a client (CSS pixel) position, unless `force` is false and it
	 * is there already. False if no desktop pixel is in sight.
	 */
	moveTo(x: number, y: number, force?: boolean): unknown;
	/** A left-drag moved the finger here, and ended. */
	dragTo?(p: { clientX: number; clientY: number }): void;
	dragEnd?(): void;
	queueScroll(dx: number, dy: number): void;
	/** Pan the view by CSS pixels. */
	panBy?(dx: number, dy: number): void;
	deskPerPx(): number;
	/** A tap was recognized and clicked. */
	tapped?(): void;
}

export function createTouch(app: App, hooks: Hooks) {
	const { send } = app;
	const pts = new Map<number, { x: number; y: number }>();
	let mode: 'pending' | 'drag' | 'scroll' | 'pan' | 'done' | null = null;
	let start = { x: 0, y: 0 };
	let startGeometry = '';
	let timer: ReturnType<typeof setTimeout> | undefined;
	let lastMid: [number, number] = [0, 0];
	/** In a gesture that saw a 1:1 view: the geometry it last put the remote pointer in. */
	let placed = '';
	/** Where the dragging finger is. */
	let finger = { x: 0, y: 0 };
	/** The last tap, while the next one may chain onto it: any other gesture or a change
	 * of the surface's geometry ends the chain. */
	let lastTap: { x: number; y: number; t: number; geometry: string } | null =
		null;
	const geometry = () => {
		const r = app.surface.getBoundingClientRect();
		const { desk, view } = app;
		const shown = `${view.mode},${view.x},${view.y},${desk.w},${desk.h}`;
		return `${r.left},${r.top},${r.width},${r.height},${shown},${hooks.deskPerPx()}`;
	};
	const mid = (): [number, number] => {
		let x = 0,
			y = 0;
		for (const p of pts.values()) {
			x += p.x;
			y += p.y;
		}
		return [x / pts.size, y / pts.size];
	};
	const click = (button: number) => {
		send(cmd.button(button, true));
		send(cmd.button(button, false));
	};

	/**
	 * Puts the remote pointer back under the fingers where a 1:1 view, or a switch from one,
	 * has moved the desktop below them. False if no desktop pixel is in sight.
	 */
	function place(x: number, y: number, force: boolean): boolean {
		const g = geometry();
		if (placed === g || (app.view.mode === 'fit' && !placed)) return true;
		if (hooks.moveTo(x, y, force) === false) return false;
		placed = g;
		return true;
	}

	const endDrag = () => {
		hooks.dragEnd?.();
		place(finger.x, finger.y, false);
		send(cmd.button(1, false));
	};

	function down(e: PointerEvent) {
		try {
			app.surface.setPointerCapture(e.pointerId);
		} catch {}
		pts.set(e.pointerId, { x: e.clientX, y: e.clientY });
		if (pts.size === 1) {
			mode = 'pending';
			placed = '';
			start = { x: e.clientX, y: e.clientY };
			startGeometry = geometry();
			if (lastTap && lastTap.geometry !== startGeometry) lastTap = null;
			timer = setTimeout(() => {
				if (mode !== 'pending') return;
				lastTap = null;
				if (hooks.moveTo(start.x, start.y) !== false) click(3);
				mode = 'done';
				navigator.vibrate?.(10);
			}, LONG_PRESS);
		} else if (pts.size === 2) {
			clearTimeout(timer);
			lastTap = null;
			if (mode === 'drag') endDrag();
			mode = 'scroll';
			placed = '';
			lastMid = mid();
		} else if (pts.size === 3 && app.view.mode === '1:1') {
			mode = 'pan';
			lastMid = mid();
		}
	}
	function move(e: PointerEvent) {
		const p = pts.get(e.pointerId);
		if (!p) return;
		p.x = e.clientX;
		p.y = e.clientY;
		if (mode === 'pending' && Math.hypot(p.x - start.x, p.y - start.y) > SLOP) {
			clearTimeout(timer);
			lastTap = null;
			if (hooks.moveTo(start.x, start.y) === false) mode = 'done';
			else {
				mode = 'drag';
				finger = p;
				send(cmd.button(1, true));
			}
		}
		if (mode === 'drag') {
			if (app.view.mode === 'fit') hooks.moveTo(p.x, p.y);
			else if (hooks.moveTo(p.x, p.y, false) !== false) placed = geometry();
			hooks.dragTo?.(e);
		} else if (mode === 'pan') {
			const m = mid();
			hooks.panBy?.(lastMid[0] - m[0], lastMid[1] - m[1]);
			lastMid = m;
		} else if (mode === 'scroll' && pts.size >= 2) {
			const m = mid(),
				k = hooks.deskPerPx();
			const [dx, dy] = [lastMid[0] - m[0], lastMid[1] - m[1]];
			lastMid = m;
			if (place(m[0], m[1], true)) hooks.queueScroll(dx * k, dy * k);
		}
	}
	function up(e: PointerEvent) {
		if (!pts.delete(e.pointerId)) return;
		if (mode === 'pending') {
			clearTimeout(timer);
			const now = performance.now();
			const g = geometry();
			const d = lastTap
				? Math.hypot(start.x - lastTap.x, start.y - lastTap.y)
				: Infinity;
			const at =
				lastTap &&
				lastTap.geometry === g &&
				startGeometry === g &&
				now - lastTap.t < MULTI_TAP_MS &&
				d < MULTI_TAP_PX &&
				d * hooks.deskPerPx() < MULTI_TAP_DESK_PX
					? lastTap
					: start;
			lastTap = { x: at.x, y: at.y, t: now, geometry: g };
			if (hooks.moveTo(at.x, at.y) !== false) click(1);
			hooks.tapped?.();
			mode = 'done';
		} else if (mode === 'drag') {
			endDrag();
			mode = 'done';
		} else if (mode === 'pan' || (mode === 'scroll' && pts.size < 2))
			mode = 'done';
		if (pts.size === 0) mode = null;
	}
	function cancel(e: PointerEvent) {
		clearTimeout(timer);
		lastTap = null;
		if (mode === 'drag') endDrag();
		if (mode === 'pan') mode = 'done';
		pts.delete(e.pointerId);
		if (pts.size === 0) mode = null;
	}
	/** The view's mode changed: three fingers, which pan in one and scroll in the other, start over. */
	function modeChanged() {
		if (mode === 'pan' || pts.size > 2) mode = 'done';
	}
	/** Another device moved the remote pointer. */
	function displaced() {
		if (placed) placed = 'elsewhere';
	}
	/** Stops the long-press timer for good (embedded: on unmount). */
	function dispose() {
		clearTimeout(timer);
		timer = undefined;
	}
	return { down, move, up, cancel, modeChanged, displaced, dispose };
}
