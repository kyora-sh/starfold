import { el, type App } from './app';

const hints = {
	low: 'Use less data on slower connections.',
	mid: 'Default balance of detail and bandwidth.',
	high: 'Keep more detail in motion. Uses more data.',
	custom: 'Use 10–30 FPS and 1–30 Mbps. Actual rates depend on the connection.',
};

export type Choice =
	| { preset: Exclude<keyof typeof hints, 'custom'> }
	| { preset: 'custom'; maxFps: number; maxMbps: number };

export type State = {
	requested: Choice;
	applied: Choice | null;
	revision: string;
};

function sameChoice(a: Choice | null, b: Choice | null): boolean {
	if (!a || !b || a.preset !== b.preset) return false;
	if (a.preset !== 'custom' || b.preset !== 'custom') return true;
	return a.maxFps === b.maxFps && a.maxMbps === b.maxMbps;
}

// The embedding proxy authenticates the owner. Never send settings over a
// viewer socket: permission to send input does not imply permission to tune.
async function request(change?: {
	requested: Choice;
	revision: string;
}): Promise<State> {
	const response = await fetch('./desktop-quality', {
		cache: 'no-store',
		mode: 'same-origin',
		redirect: 'error',
		method: change ? 'PUT' : 'GET',
		headers: { 'x-desktop-quality': '1', 'content-type': 'application/json' },
		body: change ? JSON.stringify(change) : undefined,
		signal: AbortSignal.timeout(8000),
	});
	if (!response.ok) throw response.status;
	const state: State = await response.json();
	if (!state.revision || !Object.hasOwn(hints, state.requested.preset))
		throw 502;
	return state;
}

export function setupQuality(app: App, releaseKeys: () => void) {
	const button = el<HTMLButtonElement>('quality-btn');
	const dialog = el<HTMLDialogElement>('quality');
	const form = dialog.querySelector('form')!;
	const closeBtn = el<HTMLButtonElement>('quality-close');
	const presets = el<HTMLFieldSetElement>('quality-presets');
	const limits = el<HTMLFieldSetElement>('quality-limits');
	const fps = el<HTMLInputElement>('quality-fps');
	const mbps = el<HTMLInputElement>('quality-mbps');
	const submit = el<HTMLButtonElement>('quality-submit');
	const status = el<HTMLElement>('quality-status');
	const radios = form.elements.namedItem('preset') as RadioNodeList;
	let current: Choice | null = null;
	let revision = '';
	let dirty = false;
	let busy = false;
	let conflict = false;
	let generation = 0;

	function formChoice(): Choice {
		const preset = radios.value as Choice['preset'];
		return preset === 'custom'
			? { preset, maxFps: fps.valueAsNumber, maxMbps: mbps.valueAsNumber }
			: { preset };
	}

	function showChoice() {
		const custom = radios.value === 'custom';
		limits.hidden = !custom;
		limits.disabled = !custom || busy;
		el('quality-hint').textContent =
			hints[radios.value as keyof typeof hints] ?? '';
	}

	function setControlsDisabled(disabled: boolean) {
		presets.disabled = disabled;
		limits.disabled = disabled || radios.value !== 'custom';
		submit.disabled = disabled;
	}

	function sync(state: State) {
		const prevRevision = revision;
		const value = state.requested;
		current = value;
		if (!dirty) {
			radios.value = value.preset;
			if (value.preset === 'custom') {
				fps.valueAsNumber = value.maxFps;
				mbps.valueAsNumber = value.maxMbps;
			}
			showChoice();
			conflict = false;
		} else {
			dirty = !sameChoice(formChoice(), current);
			conflict =
				dirty &&
				(conflict || (!!prevRevision && prevRevision !== state.revision));
		}
		submit.textContent = dirty ? 'Apply' : 'Done';
		status.textContent = conflict
			? 'Settings changed. Apply to replace them.'
			: state.applied
				? 'Applies to all viewers'
				: 'Waiting for the viewer';
		revision = state.revision;
	}

	form.addEventListener('input', () => {
		dirty = !sameChoice(formChoice(), current);
		if (!dirty) conflict = false;
		submit.textContent = dirty ? 'Apply' : 'Done';
		if (!conflict) status.textContent = 'Applies to all viewers';
		showChoice();
	});
	closeBtn.addEventListener('click', () => dialog.close());
	dialog.addEventListener('click', (event) => {
		if (event.target === dialog) dialog.close();
	});
	dialog.addEventListener('close', () =>
		app.kbd.focus({ preventScroll: true })
	);
	button.addEventListener('mousedown', (e) => e.preventDefault());
	button.addEventListener('click', async () => {
		releaseKeys();
		dialog.showModal();
		if (busy) return;
		const id = ++generation;
		submit.disabled = true;
		try {
			const state = await request();
			if (id === generation) sync(state);
		} catch {
			if (id === generation)
				status.textContent = 'Could not refresh. Reopen to retry.';
			return;
		}
		if (id === generation) submit.disabled = false;
	});
	form.addEventListener('submit', async (event) => {
		event.preventDefault();
		if (busy || submit.disabled) return;
		if (!dirty) return dialog.close();
		const requested = formChoice();
		busy = true;
		setControlsDisabled(true);
		status.textContent = 'Applying…';
		try {
			const state = await request({ requested, revision });
			dirty = conflict = false;
			sync(state);
			status.textContent = state.applied
				? 'Applied to all viewers'
				: 'Saved for next connection';
		} catch (error) {
			if (error === 409) {
				try {
					sync(await request());
				} catch {
					status.textContent = 'Reopen to refresh your settings.';
				}
			} else status.textContent = 'Could not apply. Try again.';
		} finally {
			busy = false;
			setControlsDisabled(false);
			showChoice();
		}
	});
	return async (enabled: boolean) => {
		const id = ++generation;
		button.hidden = true;
		if (!enabled) {
			dialog.close();
			return;
		}
		try {
			const state = await request();
			if (id !== generation) return;
			sync(state);
			submit.disabled = busy;
			button.hidden = false;
		} catch {
			// A shared link or an older proxy has no owner controls.
		}
	};
}
