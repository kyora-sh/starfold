// Type-checked only: what pages built against the embed's published types rely on.
import type {
	Handle,
	MountOptions,
	ViewHandle,
	ViewMode,
	Viewport,
	mount,
} from '../src/embed/index';

export const older: Handle = { connect() {}, unmount() {} };
export const options: MountOptions = {
	connect: { url: 'wss://host.example/ws' },
};
export const views: ViewMode[] = ['fit', '1:1'];
export const actual: MountOptions = { ...options, view: views[1] };
export const sizes: Viewport[] = [];
export const device: MountOptions = {
	...options,
	resize: 'device',
	onViewport({ width, height, devicePixelRatio }) {
		sizes.push({ width, height, devicePixelRatio });
	},
};
// @ts-expect-error no other views
export const other: MountOptions = { ...options, view: '2:1' };
export function use(m: typeof mount, box: HTMLElement): ViewHandle {
	const handle = m(box, actual);
	handle.setView('1:1');
	handle.setView('fit');
	// @ts-expect-error no other views
	handle.setView('2:1');
	return handle;
}
