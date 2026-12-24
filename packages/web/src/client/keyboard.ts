// Keyboard, IME and paste input. Keys are sent as X keysyms; the server maps them to
// keycodes, so the browser's layout decides what each key types.
import { Bin, cmd } from '../protocol';
import type { App } from './app';
import type { Clipboard } from './clipboard';
import { listeners } from './listeners';

const NAMED: Record<string, number> = {
	Backspace: 0xff08,
	Tab: 0xff09,
	Enter: 0xff0d,
	Escape: 0xff1b,
	Delete: 0xffff,
	Home: 0xff50,
	ArrowLeft: 0xff51,
	ArrowUp: 0xff52,
	ArrowRight: 0xff53,
	ArrowDown: 0xff54,
	PageUp: 0xff55,
	PageDown: 0xff56,
	End: 0xff57,
	Insert: 0xff63,
	CapsLock: 0xffe5,
	NumLock: 0xff7f,
	ScrollLock: 0xff14,
	Pause: 0xff13,
	PrintScreen: 0xff61,
	ContextMenu: 0xff67,
	AltGraph: 0xfe03,
	' ': 0x20,
};
for (let i = 1; i <= 24; i++) NAMED['F' + i] = 0xffbd + i;
const XK_BACKSPACE = 0xff08,
	XK_RETURN = 0xff0d,
	XK_DELETE = 0xffff;

const QWERTY_PUNCT: Record<string, [string, string]> = {
	Backquote: ['`', '~'],
	Minus: ['-', '_'],
	Equal: ['=', '+'],
	BracketLeft: ['[', '{'],
	BracketRight: [']', '}'],
	Backslash: ['\\', '|'],
	Semicolon: [';', ':'],
	Quote: ["'", '"'],
	Comma: [',', '<'],
	Period: ['.', '>'],
	Slash: ['/', '?'],
};

// non-latin layouts report the local letter even in shortcuts, e.g. ctrl+w gives ц.
function shortcutKey(e: KeyboardEvent): string {
	const k = e.key;
	if (!(e.ctrlKey || e.metaKey) || e.getModifierState('AltGraph')) return k;
	if (!/^\p{L}$/u.test(k) || /\p{Script=Latin}/u.test(k)) return k;
	const letter = /^Key([A-Z])$/.exec(e.code)?.[1];
	if (letter) return e.shiftKey ? letter : letter.toLowerCase();
	return QWERTY_PUNCT[e.code]?.[e.shiftKey ? 1 : 0] ?? k;
}

/** Keysym of a printable character (Latin-1 directly, Unicode via 0x01000000 + code point). */
const charKeysym = (cp: number) =>
	(cp >= 0x20 && cp <= 0x7e) || (cp >= 0xa0 && cp <= 0xff)
		? cp
		: 0x01000000 + cp;

async function toPng(file: File): Promise<ArrayBuffer> {
	if (file.type === 'image/png') return file.arrayBuffer();
	const bmp = await createImageBitmap(file);
	const c = new OffscreenCanvas(bmp.width, bmp.height);
	c.getContext('2d')!.drawImage(bmp, 0, 0);
	return (await c.convertToBlob({ type: 'image/png' })).arrayBuffer();
}

/**
 * `embedded`: focus waits for the user instead of being taken at once on a top-level page, and
 * when focus moves to another field of the page each held key is released and a paste
 * shortcut still waiting for its paste is dropped.
 */
export function setupKeyboard(
	app: App,
	clipboard: Clipboard,
	onInteract: () => void,
	embedded = false
) {
	const { kbd, surface, send, isMac } = app;
	const ls = listeners();
	let disposed = false;
	const XK_CONTROL_L = 0xffe3,
		XK_CONTROL_R = 0xffe4,
		XK_SUPER_L = 0xffeb,
		XK_SUPER_R = 0xffec;
	const BY_CODE: Record<string, number> = {
		ShiftLeft: 0xffe1,
		ShiftRight: 0xffe2,
		AltLeft: 0xffe9,
		AltRight: 0xffea,
		NumpadEnter: 0xff0d,
	};
	// The shortcut key is Command on a Mac and Control elsewhere. Linux desktops get
	// Control for a Mac viewer's Command; a Mac desktop gets Command for another
	// viewer's Control (and Control for its Windows/Super key).
	function modifierKeysym(code: string): number | undefined {
		const isCtrl = code.startsWith('Control');
		const isMeta = code.startsWith('Meta') || code.startsWith('OS');
		if (!isCtrl && !isMeta) return undefined;
		const right = code.endsWith('Right');
		const ctrl = right ? XK_CONTROL_R : XK_CONTROL_L;
		const sup = right ? XK_SUPER_R : XK_SUPER_L;
		if (app.remoteMac) return isMac === isCtrl ? ctrl : sup;
		if (isMac && code.startsWith('Meta')) return ctrl;
		return isCtrl ? ctrl : sup;
	}

	function keysymOf(e: KeyboardEvent, k: string): number {
		const mod = modifierKeysym(e.code);
		if (mod !== undefined) return mod;
		if (BY_CODE[e.code] !== undefined) {
			if (e.code === 'AltRight' && e.key === 'AltGraph') return 0xfe03;
			return BY_CODE[e.code];
		}
		if (NAMED[k] !== undefined) return NAMED[k];
		if (!k || k === 'Dead' || k === 'Unidentified' || k === 'Process') return 0;
		if ([...k].length !== 1) return 0;
		return charKeysym(k.codePointAt(0)!);
	}

	const down = new Map<string, number>(); // code -> keysym
	/**
	 * A paste shortcut held back until its paste lands on the remote clipboard. `converting`:
	 * its image is being converted; `released`: its key went up meanwhile, so it is sent whole.
	 */
	type PendingPaste = {
		code: string;
		ks: number;
		timer: ReturnType<typeof setTimeout>;
		converting: boolean;
		released: boolean;
	};
	let pendingPaste: PendingPaste | null = null;
	/** Bumped by every paste event and every blur: an image converting from before is stale. */
	let pasteSeq = 0;
	const press = (code: string, ks: number) => {
		down.set(code, ks);
		send(cmd.key(ks, true));
	};
	const tap = (ks: number) => {
		send(cmd.key(ks, true));
		send(cmd.key(ks, false));
	};
	function release(code: string) {
		const ks = down.get(code);
		if (ks === undefined) return;
		down.delete(code);
		send(cmd.key(ks, false));
	}
	function releaseAll() {
		if (pendingPaste) pendingPaste.released = true;
		down.clear();
		send(cmd.releaseAll);
	}
	function dropPaste() {
		if (pendingPaste) clearTimeout(pendingPaste.timer);
		pendingPaste = null;
	}
	function flushPaste(p = pendingPaste) {
		if (!p || pendingPaste !== p) return;
		pendingPaste = null;
		clearTimeout(p.timer);
		if (!isMac && !p.released) return press(p.code, p.ks);
		const accelHeld = [...down.keys()].some((c) =>
			isMac ? /^(Meta|OS)/.test(c) : c.startsWith('Control')
		);
		const accel = accelHeld
			? undefined
			: modifierKeysym(isMac ? 'MetaLeft' : 'ControlLeft');
		if (accel) send(cmd.key(accel, true));
		tap(p.ks);
		if (accel) send(cmd.key(accel, false));
	}

	function onKeyDown(e: KeyboardEvent) {
		if (e.isComposing) return;
		onInteract();
		const key = shortcutKey(e);
		const ks = keysymOf(e, key);
		if (!ks) return;
		const accel = isMac ? e.metaKey : e.ctrlKey;
		if (e.repeat && pendingPaste?.code === e.code) {
			e.preventDefault();
			return;
		}
		if (accel && !e.altKey && (key === 'v' || key === 'V') && !e.repeat) {
			// wait for the local clipboard before sending the shortcut.
			dropPaste();
			const p: PendingPaste = {
				code: e.code,
				ks,
				timer: setTimeout(() => flushPaste(p), 150),
				converting: false,
				released: false,
			};
			pendingPaste = p;
			return;
		}
		e.preventDefault();
		// macOS can swallow keyups while Command is held. let browser repeats drive taps.
		if (
			isMac &&
			e.metaKey &&
			!/^(Shift|Control|Alt|Meta|OS|CapsLock)/.test(e.code)
		)
			return tap(ks);
		const held = down.get(e.code);
		if (e.repeat && held !== undefined) {
			send(cmd.key(held, true));
			return;
		}
		press(e.code, ks);
	}
	function onKeyUp(e: KeyboardEvent) {
		if (pendingPaste?.code === e.code) {
			if (pendingPaste.converting) pendingPaste.released = true;
			else flushPaste();
		}
		release(e.code);
		// macOS swallows keyups of keys released while Cmd is held.
		if (isMac && (e.code === 'MetaLeft' || e.code === 'MetaRight')) {
			for (const code of down.keys())
				if (!/^(Shift|Control|Alt|Meta)/.test(code)) release(code);
		}
	}
	for (const target of [kbd, surface]) {
		ls.on(target, 'keydown', onKeyDown);
		ls.on<KeyboardEvent>(target, 'keyup', (e) => {
			e.preventDefault();
			onKeyUp(e);
		});
	}
	// the toolbar can take the focus while a key is down.
	ls.on<KeyboardEvent>(window, 'keyup', onKeyUp);

	function onPaste(e: ClipboardEvent) {
		e.preventDefault();
		const seq = ++pasteSeq;
		const dt = e.clipboardData;
		const text = dt?.getData('text/plain');
		if (text) {
			clipboard.noteLocal(text);
			send(cmd.clipboard(text));
			flushPaste();
			return;
		}
		const file = dt
			? [...dt.items]
					.find((i) => i.kind === 'file' && i.type.startsWith('image/'))
					?.getAsFile()
			: null;
		if (!file) {
			flushPaste();
			return;
		}
		// Hold the paste shortcut until the image is on the remote clipboard.
		const own = pendingPaste;
		if (own) {
			clearTimeout(own.timer);
			own.converting = true;
			own.timer = setTimeout(() => flushPaste(own), 3000);
		}
		// Upload and shortcut run in one continuation, so no blur can fall between them.
		function upload(png: ArrayBuffer) {
			if (disposed || seq !== pasteSeq) return;
			app.sendBin(Bin.ClipImageUp, new Uint8Array(png));
			if (own) flushPaste(own);
		}
		function failed(err: unknown) {
			console.warn('[starfold] image paste failed', err);
			if (own && pendingPaste === own) dropPaste();
		}
		toPng(file).then(upload, failed);
	}
	ls.on(kbd, 'paste', onPaste);
	// webkit can send paste to the selection, even with the keyboard field focused.
	ls.on<ClipboardEvent>(window, 'paste', (e) => {
		if (e.defaultPrevented || e.target === kbd) return;
		if (
			embedded &&
			document.activeElement !== kbd &&
			document.activeElement !== surface
		)
			return;
		const target = e.composedPath()[0] as HTMLElement | undefined;
		if (
			target?.localName === 'input' ||
			target?.localName === 'textarea' ||
			target?.isContentEditable
		)
			return;
		onPaste(e);
	});

	// Text that arrives without usable keydowns (IME, dead-key composition, mobile
	// keyboards, insertText) is typed as individual keysyms.
	function typeText(text: string) {
		for (const ch of text)
			tap(ch === '\n' ? XK_RETURN : charKeysym(ch.codePointAt(0)!));
	}
	ls.on<CompositionEvent>(kbd, 'compositionend', (e) => {
		if (e.data) typeText(e.data);
		kbd.value = '';
	});
	ls.on(kbd, 'input', (e) => {
		const ie = e as InputEvent;
		if (ie.isComposing) return;
		// On-screen keyboards often deliver text and edits only as input events.
		if (ie.inputType === 'insertText' && ie.data) typeText(ie.data);
		else if (ie.inputType === 'deleteContentBackward') tap(XK_BACKSPACE);
		else if (ie.inputType === 'deleteContentForward') tap(XK_DELETE);
		else if (
			ie.inputType === 'insertLineBreak' ||
			ie.inputType === 'insertParagraph'
		)
			tap(XK_RETURN);
		kbd.value = '';
	});
	ls.on(window, 'blur', releaseAll);
	if (embedded)
		ls.on(kbd, 'blur', () => {
			dropPaste();
			pasteSeq++;
			for (const code of down.keys()) release(code);
		});
	let lastTouch = false;
	ls.on<PointerEvent>(
		surface,
		'pointerdown',
		(e) => {
			lastTouch = e.pointerType === 'touch';
		},
		{ capture: true }
	);
	ls.on(surface, 'focus', () => {
		if (!embedded && lastTouch && !kbd.dataset.soft) return;
		kbd.focus({ preventScroll: true });
	});
	if (!embedded && !app.inIframe) kbd.focus({ preventScroll: true });

	return {
		releaseAll,
		/** Removes every listener and a pending paste's timer; a paste still converting sends nothing. */
		dispose() {
			disposed = true;
			ls.off();
			dropPaste();
		},
	};
}
