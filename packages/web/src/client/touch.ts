// Touch: tap = click, drag = left-drag, long press = right click, two fingers =
// scroll (content follows the fingers).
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
	queueScroll(dx: number, dy: number): void;
	deskPerPx(): number;
	/** A tap was recognized and clicked. */
	tapped?(): void;
}

export function createTouch(app: App, hooks: Hooks) {
	const { send } = app;
	const pts = new Map<number, { x: number; y: number }>();
	let mode: 'pending' | 'drag' | 'scroll' | 'done' | null = null;
	let start = { x: 0, y: 0 };
	let startGeometry = '';
	let timer: ReturnType<typeof setTimeout> | undefined;
	let lastMid: [number, number] = [0, 0];
	/** This gesture has seen a 1:1 view, where the desktop can move under the fingers. */
	let moving = false;
	/** Where a drag is, or a scroll began. */
	let target = { x: 0, y: 0 };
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

	const endDrag = () => {
		if (moving) hooks.moveTo(target.x, target.y, false);
		send(cmd.button(1, false));
	};

	function down(e: PointerEvent) {
		try {
			app.surface.setPointerCapture(e.pointerId);
		} catch {}
		pts.set(e.pointerId, { x: e.clientX, y: e.clientY });
		if (pts.size === 1) {
			mode = 'pending';
			moving = app.view.mode === '1:1';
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
			lastMid = mid();
			target = { x: lastMid[0], y: lastMid[1] };
		} else if (mode === 'scroll') lastMid = mid();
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
				target = p;
				send(cmd.button(1, true));
			}
		}
		if (mode === 'drag') {
			hooks.moveTo(p.x, p.y, app.view.mode === 'fit');
		} else if (mode === 'scroll' && pts.size >= 2) {
			const m = mid(),
				k = hooks.deskPerPx();
			const [dx, dy] = [lastMid[0] - m[0], lastMid[1] - m[1]];
			lastMid = m;
			// The remote pointer may be out of sight, or moved since by the mouse.
			if (!moving || hooks.moveTo(target.x, target.y, false) !== false)
				hooks.queueScroll(dx * k, dy * k);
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
		} else if (mode === 'scroll') {
			if (pts.size < 2) mode = 'done';
			else lastMid = mid();
		}
		if (pts.size === 0) mode = null;
	}
	function cancel(e: PointerEvent) {
		clearTimeout(timer);
		lastTap = null;
		if (mode === 'drag') endDrag();
		pts.delete(e.pointerId);
		if (pts.size === 0) mode = null;
	}
	/** The view's mode changed: the desktop moved under the fingers. */
	function modeChanged() {
		moving = true;
		if (mode === 'scroll') target = { x: lastMid[0], y: lastMid[1] };
	}
	/** Stops the long-press timer for good (embedded: on unmount). */
	function dispose() {
		clearTimeout(timer);
		timer = undefined;
	}
	return { down, move, up, cancel, modeChanged, dispose };
}
