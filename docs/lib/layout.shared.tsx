import type { BaseLayoutProps } from 'fumadocs-ui/layouts/shared';
import { repo } from './packages';

export const site = 'https://starfold.kyora.sh';

/** Where the pages are; next.config.mjs sends / there. */
export const base = '/docs';

export function baseOptions(): BaseLayoutProps {
	return {
		nav: { title: 'starfold', url: base },
		githubUrl: `https://github.com/${repo}`,
	};
}
