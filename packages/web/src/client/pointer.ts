// Mouse, wheel/trackpad and touch input on the desktop surface.
import { cmd } from '../protocol';
import type { App } from './app';
import { listeners } from './listeners';
import { createTouch } from './touch';

/** DOM button -> X button (left, middle, right, back, forward). */
const BUTTONS = [1, 2, 3, 8, 9];

/** `onTap`: called after a touch tap has clicked. */
export function setupPointer(
	app: App,
	onInteract: () => void,
	onTap?: () => void
) {
	const { surface, send } = app;
	const ls = listeners();

	function rect() {
		if (!app.desk.w || surface.style.visibility === 'hidden') return null;
		const r = surface.getBoundingClientRect();
		return r.width && r.height ? r : null;
	}

	// in 1:1 the pixel that holds the point, give or take the layout's rounding
	const quantize = (v: number) =>
		app.view.mode === '1:1' ? Math.floor(v + 1 / 32) : Math.round(v);
	function toDesk(
		p: { clientX: number; clientY: number },
		r: DOMRect
	): [number, number] {
		const x = quantize(((p.clientX - r.left) * app.desk.w) / r.width);
		const y = quantize(((p.clientY - r.top) * app.desk.h) / r.height);
		return [
			Math.max(0, Math.min(app.desk.w - 1, x)),
			Math.max(0, Math.min(app.desk.h - 1, y)),
		];
	}
	let lastMove = '';
	function move(p: { clientX: number; clientY: number }, force = false) {
		const r = rect();
		if (!r) return false;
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
	const deskPerPx = () => {
		const r = rect();
		return r ? app.desk.w / r.width : 0;
	};

	const touch = createTouch(app, {
		moveTo: (x, y) => move({ clientX: x, clientY: y }, true),
		queueScroll,
		deskPerPx,
		tapped: onTap,
	});

	ls.on<PointerEvent>(surface, 'pointermove', (e) => {
		if (e.pointerType === 'touch') touch.move(e);
		else move(e);
	});
	ls.on<PointerEvent>(surface, 'pointerdown', (e) => {
		e.preventDefault();
		onInteract();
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
		if (!move(e) && !surface.hasPointerCapture(e.pointerId)) return;
		send(cmd.button(BUTTONS[e.button] || 1, false));
	});
	ls.on<PointerEvent>(surface, 'pointercancel', (e) => {
		if (e.pointerType === 'touch') touch.cancel(e);
		else send(cmd.releaseAll);
	});
	ls.on(surface, 'contextmenu', (e) => e.preventDefault());
	ls.on<WheelEvent>(
		surface,
		'wheel',
		(e) => {
			if (e.altKey && app.view.mode === '1:1') return;
			e.preventDefault();
			if (!move(e)) return;
			const k =
				(e.deltaMode === 1 ? 40 : e.deltaMode === 2 ? 800 : 1) * deskPerPx();
			queueScroll(e.deltaX * k, e.deltaY * k);
		},
		{ passive: false }
	);
	return {
		/** Removes every listener and cancels the queued scroll and the touch timer. */
		dispose() {
			ls.off();
			if (queued) cancelAnimationFrame(frame);
			queued = false;
			touch.dispose();
		},
	};
}
