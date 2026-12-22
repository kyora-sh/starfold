import { afterEach, beforeEach, describe, expect, test } from 'bun:test';
import type { App } from '../src/client/app';
import { setupQuality, type State } from '../src/client/quality';
import { FakeEl, install } from './fakedom';

class QualityEl extends FakeEl {
	hidden = false;
	disabled = false;
	open = false;
	valueAsNumber = 0;
	private map = new Map<string, unknown>();
	override querySelector(sel: string) {
		return (this.map.get(sel) as QualityEl | undefined) ?? null;
	}
	register(sel: string, child: unknown) {
		this.map.set(sel, child);
	}
	showModal() {
		this.open = true;
	}
	close() {
		if (!this.open) return;
		this.open = false;
		this.dispatchEvent(new Event('close'));
	}
}

function fire(el: EventTarget, type: string) {
	el.dispatchEvent(new Event(type, { cancelable: true }));
}

function tick() {
	return new Promise((resolve) => setTimeout(resolve, 0));
}

function makeFixture() {
	const ids = new Map<string, QualityEl>();
	const make = (id: string, tag: string) => {
		const node = new QualityEl(tag);
		ids.set(id, node);
		return node;
	};
	const button = make('quality-btn', 'button');
	const dialog = make('quality', 'dialog');
	const form = new QualityEl('form');
	const closeBtn = make('quality-close', 'button');
	const presets = make('quality-presets', 'fieldset');
	const limits = make('quality-limits', 'fieldset');
	const hint = make('quality-hint', 'p');
	const fps = make('quality-fps', 'input');
	const mbps = make('quality-mbps', 'input');
	const status = make('quality-status', 'span');
	const submit = make('quality-submit', 'button');
	const kbd = make('kbd', 'textarea');
	const radios = { value: 'mid' };
	(form as unknown as Record<string, unknown>).elements = {
		namedItem: (name: string) => (name === 'preset' ? radios : null),
	};
	dialog.register('form', form);
	button.hidden = true;
	fps.valueAsNumber = 30;
	mbps.valueAsNumber = 12;

	const env = install();
	(env.document as Record<string, unknown>).getElementById = (id: string) =>
		ids.get(id) ?? null;

	let released = 0;
	const app = { kbd, readOnly: false } as unknown as App;
	const enable = setupQuality(app, () => {
		released++;
	});
	return {
		env,
		enable,
		button,
		dialog,
		form,
		closeBtn,
		presets,
		limits,
		hint,
		fps,
		mbps,
		status,
		submit,
		kbd,
		radios,
		get released() {
			return released;
		},
	};
}

const origFetch = globalThis.fetch;

describe('setupQuality', () => {
	let f: ReturnType<typeof makeFixture>;
	beforeEach(() => {
		f = makeFixture();
	});
	afterEach(() => {
		globalThis.fetch = origFetch;
		f.env.restore();
	});

	test('stays hidden when disabled or when owner request fails', async () => {
		let calls = 0;
		globalThis.fetch = (async () => {
			calls++;
			return new Response('', { status: 401 });
		}) as unknown as typeof fetch;

		await f.enable(false);
		expect(f.button.hidden).toBe(true);
		expect(calls).toBe(0);

		await f.enable(true);
		expect(f.button.hidden).toBe(true);
		expect(calls).toBe(1);
	});

	test('syncs owner state, clears dirty when reverted, preserves draft across Escape', async () => {
		let state: State = {
			requested: { preset: 'mid' },
			applied: { preset: 'mid' },
			revision: 'a'.repeat(32),
		};
		const puts: unknown[] = [];
		globalThis.fetch = (async (_url: string, init?: RequestInit) => {
			if (init?.method === 'PUT') {
				const body = JSON.parse(String(init.body));
				puts.push(body);
				state = {
					requested: body.requested,
					applied: body.requested,
					revision: 'b'.repeat(32),
				};
			}
			return Response.json(state);
		}) as unknown as typeof fetch;

		await f.enable(true);
		expect(f.button.hidden).toBe(false);
		expect(f.radios.value).toBe('mid');
		expect(f.submit.textContent).toBe('Done');
		expect(f.limits.hidden).toBe(true);

		fire(f.button, 'click');
		await tick();
		expect(f.released).toBe(1);
		expect(f.dialog.open).toBe(true);

		// Switching to high marks dirty; reverting back to mid clears dirty.
		f.radios.value = 'high';
		fire(f.form, 'input');
		expect(f.submit.textContent).toBe('Apply');
		f.radios.value = 'mid';
		fire(f.form, 'input');
		expect(f.submit.textContent).toBe('Done');

		// Custom draft survives closing the dialog (Escape / scrim click).
		f.radios.value = 'custom';
		f.fps.valueAsNumber = 20;
		f.mbps.valueAsNumber = 6;
		fire(f.form, 'input');
		expect(f.limits.hidden).toBe(false);
		expect(f.limits.disabled).toBe(false);
		f.dialog.close();
		expect(f.kbd.focused).toBe(1);

		fire(f.button, 'click');
		await tick();
		expect(f.radios.value).toBe('custom');
		expect(f.fps.valueAsNumber).toBe(20);
		expect(f.mbps.valueAsNumber).toBe(6);
		expect(f.submit.textContent).toBe('Apply');

		fire(f.form, 'submit');
		await tick();
		expect(puts).toEqual([
			{
				requested: { preset: 'custom', maxFps: 20, maxMbps: 6 },
				revision: 'a'.repeat(32),
			},
		]);
		expect(f.status.textContent).toBe('Applied to all viewers');
		expect(f.submit.textContent).toBe('Done');
	});

	test('preserves draft on 409 conflict and lets the user re-apply', async () => {
		let rev = 'a'.repeat(32);
		let serverChoice: State['requested'] = { preset: 'mid' };
		let putCount = 0;
		globalThis.fetch = (async (_url: string, init?: RequestInit) => {
			if (init?.method === 'PUT') {
				putCount++;
				const body = JSON.parse(String(init.body));
				if (body.revision !== rev) return new Response('', { status: 409 });
				serverChoice = body.requested;
				rev = 'c'.repeat(32);
			}
			return Response.json({
				requested: serverChoice,
				applied: serverChoice,
				revision: rev,
			});
		}) as unknown as typeof fetch;

		await f.enable(true);
		// Another participant changes settings to low before our PUT lands.
		serverChoice = { preset: 'low' };
		rev = 'b'.repeat(32);

		f.radios.value = 'high';
		fire(f.form, 'input');
		fire(f.form, 'submit');
		await tick();
		expect(putCount).toBe(1);
		expect(f.radios.value).toBe('high');
		expect(f.status.textContent).toBe(
			'Settings changed. Apply to replace them.'
		);

		// Re-applying writes with the refreshed revision.
		fire(f.form, 'submit');
		await tick();
		expect(putCount).toBe(2);
		expect(serverChoice).toEqual({ preset: 'high' });
		expect(f.status.textContent).toBe('Applied to all viewers');
	});

	test('keeps draft and shows error message on failed PUT', async () => {
		const initial: State = {
			requested: { preset: 'mid' },
			applied: { preset: 'mid' },
			revision: 'a'.repeat(32),
		};
		globalThis.fetch = (async (_url: string, init?: RequestInit) => {
			if (init?.method === 'PUT') return new Response('', { status: 502 });
			return Response.json(initial);
		}) as unknown as typeof fetch;

		await f.enable(true);
		f.radios.value = 'high';
		fire(f.form, 'input');
		fire(f.form, 'submit');
		await tick();
		expect(f.radios.value).toBe('high');
		expect(f.submit.textContent).toBe('Apply');
		expect(f.status.textContent).toBe('Could not apply. Try again.');
		expect(f.presets.disabled).toBe(false);
		expect(f.submit.disabled).toBe(false);
	});

	test('re-enables Apply when an overlapping hello refresh supersedes the click GET', async () => {
		const initial: State = {
			requested: { preset: 'mid' },
			applied: { preset: 'mid' },
			revision: 'a'.repeat(32),
		};
		const resolvers: Array<(r: Response) => void> = [];
		globalThis.fetch = (() =>
			new Promise<Response>((resolve) => {
				resolvers.push(resolve);
			})) as unknown as typeof fetch;

		const firstEnable = f.enable(true);
		resolvers.shift()!(Response.json(initial));
		await firstEnable;

		fire(f.button, 'click');
		expect(f.submit.disabled).toBe(true);
		const overlapEnable = f.enable(true);
		resolvers.shift()!(Response.json(initial));
		resolvers.shift()!(Response.json(initial));
		await overlapEnable;
		await tick();

		expect(f.button.hidden).toBe(false);
		expect(f.submit.disabled).toBe(false);
	});
});
