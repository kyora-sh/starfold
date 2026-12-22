import { chmodSync, mkdirSync, statSync } from 'node:fs';

// a non-root Xvfb that can't create this directory listens only on the abstract socket, which starfold doesn't use.
export function prepareXvfb() {
	const dir = '/tmp/.X11-unix';
	try {
		if (statSync(dir, { throwIfNoEntry: false })?.isDirectory()) return;
		mkdirSync(dir, { mode: 0o1777 });
		chmodSync(dir, 0o1777);
	} catch (cause) {
		if (cause.code === 'EEXIST' && statSync(dir).isDirectory()) return;
		throw new Error(
			'Xvfb needs /tmp/.X11-unix. Run sudo mkdir -m 1777 /tmp/.X11-unix before the test.',
			{ cause }
		);
	}
}
