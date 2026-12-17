// Mouse, wheel/trackpad and touch input on the desktop surface.
import { cmd } from '../protocol';
import type { App } from './app';
import { listeners } from './listeners';
import { createTouch } from './touch';
import { createEdgePan } from './view';

/** DOM button -> X button (left, middle, right, back, forward). */
const BUTTONS = [1, 2, 3, 8, 9];

/**
 * The whole pixel that holds `v`. Browsers round positions to 1/64 or 1/60 CSS px, so one just
 * short of a pixel's start is on it.
 */
const pixelAt = (v: number) => Math.floor(v + 0.05);

/**
 * `panBy`: pans a 1:1 view by CSS pixels and says whether it moved. `onTap`: called after a
 * touch tap has clicked.
 */
export function setupPointer(
	app: App,
	onInteract: () => void,
	panBy: (dx: number, dy: number) => boolean,
	onTap?: () => void
) {
	const { surface, send } = app;
	const ls = listeners();

	/** The desktop pixel at `p`, or the nearest one in sight. */
	function toDesk(
		p: { clientX: number; clientY: number },
		r: DOMRect
	): [number, number] {
		const { x: left, y: top, w, h } = app.view;
		const pixel = app.view.mode === 'fit' ? Math.round : pixelAt;
		const x = pixel(((p.clientX - r.left) * w) / r.width);
		const y = pixel(((p.clientY - r.top) * h) / r.height);
		return [
			left + Math.max(0, Math.min(w - 1, x)),
			top + Math.max(0, Math.min(h - 1, y)),
		];
	}
	let lastMove = '';
	/** Sends where `p` is; false while no desktop pixel is in sight (a collapsed container). */
	function move(p: { clientX: number; clientY: number }, force = false) {
		const r = surface.getBoundingClientRect();
		if (!app.view.w || !app.view.h || !r.width || !r.height) return false;
		const s = cmd.move(...toDesk(p, r));
		if (s !== lastMove || force) {
			lastMove = s;
			send(s);
		}
		return true;
	}

	// Scroll is sent in desktop pixels, batched per frame; the server turns it into
	// smooth (pixel-precise) scrolling, or wheel clicks on X servers that can't.
	let sx = 0,
		sy = 0,
		queued = false,
		frame = 0;
	function queueScroll(dx: number, dy: number) {
		sx += dx;
		sy += dy;
		if (queued) return;
		queued = true;
		frame = requestAnimationFrame(() => {
			queued = false;
			if (Math.abs(sx) < 0.5 && Math.abs(sy) < 0.5) return;
			send(cmd.scroll(sx, sy));
			sx = 0;
			sy = 0;
		});
	}
	/** Desktop pixels per on-screen pixel. */
	const deskPerPx = () =>
		app.view.w / (surface.getBoundingClientRect().width || Infinity);

	const edge = createEdgePan(app, panBy, move);
	ls.on(window, 'blur', edge.stop);
	ls.on(document, 'visibilitychange', edge.stop);

	const touch = createTouch(app, {
		moveTo: (x, y, force = true) => move({ clientX: x, clientY: y }, force),
		dragTo: edge.to,
		dragEnd: edge.stop,
		queueScroll,
		panBy,
		deskPerPx,
		tapped: onTap,
	});

	ls.on<PointerEvent>(surface, 'pointermove', (e) => {
		if (e.pointerType === 'touch') touch.move(e);
		else {
			move(e);
			touch.displaced();
			edge.to(e);
		}
	});
	ls.on<PointerEvent>(surface, 'pointerleave', (e) => {
		if (e.pointerType !== 'touch') edge.stop();
	});
	ls.on<PointerEvent>(surface, 'pointerdown', (e) => {
		e.preventDefault();
		onInteract();
		edge.stop();
		if (e.pointerType === 'touch') {
			touch.down(e);
			return;
		}
		app.kbd.focus({ preventScroll: true });
		if (!move(e)) return;
		try {
			surface.setPointerCapture(e.pointerId);
		} catch {}
		send(cmd.button(BUTTONS[e.button] || 1, true));
	});
	ls.on<PointerEvent>(surface, 'pointerup', (e) => {
		e.preventDefault();
		if (e.pointerType === 'touch') {
			touch.up(e);
			return;
		}
		move(e);
		send(cmd.button(BUTTONS[e.button] || 1, false));
	});
	ls.on<PointerEvent>(surface, 'pointercancel', (e) => {
		edge.stop();
		if (e.pointerType === 'touch') touch.cancel(e);
		else send(cmd.releaseAll);
	});
	ls.on(surface, 'contextmenu', (e) => e.preventDefault());
	ls.on<WheelEvent>(
		surface,
		'wheel',
		(e) => {
			e.preventDefault();
			// A pan would move another window under the pointer before the scroll is sent.
			edge.stop();
			if (!move(e)) return;
			const k =
				(e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 800 : 1) * deskPerPx();
			queueScroll(e.deltaX * k, e.deltaY * k);
		},
		{ passive: false }
	);
	return {
		/** The view's mode changed: ends panning, by the edge and by fingers. */
		modeChanged() {
			edge.stop();
			touch.modeChanged();
		},
		/** Removes every listener and cancels the queued scroll and the touch timer. */
		dispose() {
			ls.off();
			if (queued) cancelAnimationFrame(frame);
			queued = false;
			edge.stop();
			touch.dispose();
		},
	};
}
