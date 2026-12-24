import { expect, it } from 'vitest';
import { conversationDisplayTitle, localizeRoleTitle } from './shell-localization';

const translations: Record<string, string> = {
  'globalRouter.entry': '总负责人',
  'routerWatchdog.entry': '故障巡检',
  'projectCoordination.coordinator': '项目负责人',
};
const translate = (key: string) => translations[key] ?? key;

it('localizes server-provisioned role titles and keeps stored titles before catalog load', () => {
  expect(localizeRoleTitle('Project coordinator', translate)).toBe('项目负责人');
  expect(localizeRoleTitle('Project coordinator', key => key)).toBe('Project coordinator');
  expect(localizeRoleTitle('Global Router', translate)).toBe('总负责人');
  expect(localizeRoleTitle('Watchdog', translate)).toBe('故障巡检');
  expect(localizeRoleTitle('Custom lead', translate)).toBe('Custom lead');
  expect(conversationDisplayTitle('Project coordinator', 'New Chat', translate)).toBe('项目负责人');
});
