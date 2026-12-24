import { afterEach, beforeEach, expect, test } from 'bun:test';
import type { App } from '../src/client/app';
import { createClipboard } from '../src/client/clipboard';
import { setupKeyboard } from '../src/client/keyboard';
import { FakeEl, install } from './fakedom';
import type { Env } from './fakedom';

let env: Env;
beforeEach(() => {
	env = install();
});
afterEach(() => env.restore());

function keyboard(isMac = false, embedded = false) {
	const sent: string[] = [];
	const kbd = new FakeEl('textarea');
	const surface = new FakeEl('div');
	const app = {
		kbd,
		surface,
		isMac,
		send: (s: string) => sent.push(s),
	} as unknown as App;
	const input = setupKeyboard(app, createClipboard(app), () => {}, embedded);
	function key(code: string, value: string, options: KeyboardEventInit = {}) {
		kbd.dispatchEvent(
			Object.assign(new Event('keydown', { cancelable: true }), {
				code,
				key: value,
				getModifierState: (name: string) =>
					name === 'AltGraph' && options.modifierAltGraph,
				...options,
			})
		);
	}
	return { kbd, surface, key, sent, input };
}

test('only non-Latin shortcut letters follow the physical US key', () => {
	const { key, sent } = keyboard();
	key('KeyW', 'ц', { ctrlKey: true });
	key('Period', 'Ю', { metaKey: true, shiftKey: true });
	key('KeyY', 'z', { ctrlKey: true });
	key('Semicolon', 'ö', { ctrlKey: true });
	key('KeyW', 'ц', { altKey: true });
	key('KeyW', 'ц', { ctrlKey: true, modifierAltGraph: true });
	expect(sent).toEqual([
		'k,119,1',
		'k,62,1',
		'k,122,1',
		'k,246,1',
		`k,${0x01000446},1`,
		`k,${0x01000446},1`,
	]);
});

test('Ctrl+V on a Cyrillic layout waits for the local clipboard', () => {
	const { key, kbd, sent } = keyboard();
	key('KeyV', 'м', { ctrlKey: true });
	expect(sent).toEqual([]);
	kbd.dispatchEvent(
		Object.assign(new Event('paste', { cancelable: true }), {
			clipboardData: { getData: () => 'local' },
		})
	);
	expect(sent).toEqual(['c,local', 'k,118,1']);
});

test('Command shortcuts tap once per keydown while modifiers stay down', () => {
	const { key, sent } = keyboard(true);
	key('MetaLeft', 'Meta', { metaKey: true });
	key('ShiftLeft', 'Shift', { metaKey: true });
	key('KeyZ', 'z', { metaKey: true });
	key('KeyZ', 'z', { metaKey: true, repeat: true });
	expect(sent).toEqual([
		'k,65507,1',
		'k,65505,1',
		'k,122,1',
		'k,122,0',
		'k,122,1',
		'k,122,0',
	]);
});

test('Command+V taps after paste even without a V keyup', () => {
	const { key, kbd, sent } = keyboard(true);
	key('MetaLeft', 'Meta', { metaKey: true });
	key('KeyV', 'v', { metaKey: true });
	expect(sent).toEqual(['k,65507,1']);
	kbd.dispatchEvent(
		Object.assign(new Event('paste', { cancelable: true }), {
			clipboardData: { getData: () => 'text' },
		})
	);
	expect(sent).toEqual(['k,65507,1', 'c,text', 'k,118,1', 'k,118,0']);
});

function windowPaste(localName: string, isContentEditable = false) {
	return window.dispatchEvent(
		Object.assign(new Event('paste', { cancelable: true }), {
			composedPath: () => [{ localName, isContentEditable }],
			clipboardData: { getData: () => 'selection' },
		})
	);
}

test('a paste dispatched to the canvas reaches only the focused embed', () => {
	const active = keyboard(false, true);
	const other = keyboard(false, true);
	env.document.activeElement = active.kbd;
	active.key('KeyV', 'v', { ctrlKey: true });
	expect(windowPaste('canvas')).toBe(false);
	expect(active.sent).toEqual(['c,selection', 'k,118,1']);
	expect(other.sent).toEqual([]);
	active.input.dispose();
	expect(windowPaste('canvas')).toBe(true);
	expect(active.sent).toHaveLength(2);
});

test('window paste leaves other editable fields alone', () => {
	const { sent } = keyboard();
	expect(windowPaste('input')).toBe(true);
	expect(windowPaste('textarea')).toBe(true);
	expect(windowPaste('div', true)).toBe(true);
	expect(sent).toEqual([]);
	expect(windowPaste('canvas')).toBe(false);
	expect(sent).toEqual(['c,selection']);
});

test('touch focus follows the toolbar keyboard toggle, mouse and pen always focus', () => {
	const { surface, kbd } = keyboard();
	const dataset = { soft: '' };
	Object.assign(kbd, { dataset });
	const initial = kbd.focused;
	function focus(pointerType: string) {
		surface.dispatchEvent(
			Object.assign(new Event('pointerdown'), { pointerType })
		);
		surface.dispatchEvent(new Event('focus'));
	}
	focus('touch');
	expect(kbd.focused).toBe(initial);
	dataset.soft = '1';
	focus('touch');
	expect(kbd.focused).toBe(initial + 1);
	dataset.soft = '';
	focus('mouse');
	focus('pen');
	expect(kbd.focused).toBe(initial + 3);
});

test('a key let go while something else on the page has the focus is released', () => {
	const { key, sent } = keyboard();
	key('KeyA', 'a');
	window.dispatchEvent(Object.assign(new Event('keyup'), { code: 'KeyA' }));
	expect(sent).toEqual(['k,97,1', 'k,97,0']);
});

test('a paste shortcut still pending when the window loses focus leaves no key down', async () => {
	const { key, sent } = keyboard();
	key('ControlLeft', 'Control', { ctrlKey: true });
	key('KeyV', 'v', { ctrlKey: true });
	window.dispatchEvent(new Event('blur'));
	await new Promise((r) => setTimeout(r, 200));
	expect(sent).toEqual([
		'k,65507,1',
		'r',
		'k,65507,1',
		'k,118,1',
		'k,118,0',
		'k,65507,0',
	]);
});
