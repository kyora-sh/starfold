import { chmodSync, mkdirSync, statSync, unlinkSync, writeFileSync } from 'node:fs';

function ensureDir(dir) {
	try {
		if (statSync(dir, { throwIfNoEntry: false })?.isDirectory()) return;
		mkdirSync(dir, { mode: 0o1777 });
		chmodSync(dir, 0o1777);
	} catch (cause) {
		if (cause.code === 'EEXIST' && statSync(dir).isDirectory()) return;
		throw new Error(
			`Xvfb needs /tmp/.X11-unix (${cause.message}). Run sudo mkdir -m 1777 /tmp/.X11-unix before the test.`,
			{ cause }
		);
	}
}

// a non-root Xvfb that can't write here listens only on the abstract socket, which starfold doesn't use.
export function prepareXvfb() {
	const dir = '/tmp/.X11-unix';
	ensureDir(dir);
	const probe = `${dir}/.starfold-probe-${process.pid}`;
	const deadline = performance.now() + 2000;
	let created = false;
	for (;;) {
		try {
			if (!created) {
				writeFileSync(probe, '', { flag: 'wx' });
				created = true;
			}
			unlinkSync(probe);
			return;
		} catch (cause) {
			if (cause.code !== 'EACCES' && cause.code !== 'EPERM') {
				throw new Error(`cannot probe /tmp/.X11-unix: ${cause.message}`, { cause });
			}
			if (performance.now() >= deadline) {
				throw new Error(
					'Xvfb needs a writable /tmp/.X11-unix (mode 1777): run sudo chmod 1777 /tmp/.X11-unix.',
					{ cause }
				);
			}
			Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 100);
		}
	}
}
