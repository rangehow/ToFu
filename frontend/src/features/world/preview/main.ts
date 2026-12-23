/** Local office preview over a recorded fixture: the same world, styles and art the application mounts,
 * inside a stand-in shell (grid, dock and a placeholder chat column). Query: ?fixture=<url>&scale=<n>.
 * The preview never talks to a server beyond loading its fixture file. */
import '../../../styles/fonts.css';
import '../../../styles/application/00-design-tokens.css';
import '../../../styles/application/01-shell-navigation.css';
import '../../../styles/application/30-ui-kit.css';
import '../../../styles/application/01-workspace-dock.css';
import '../../../styles/application/27-world-office.css';
import '../../../styles/application/03-rich-surfaces.css';
import '../../../styles/application/03-rich-choices.css';
import { ready, t } from '../../../i18n';
import { mountWorld, type ConversationDock } from '../app';
import { fixtureLive, type FixtureSnapshot } from './fixture';

const params = new URLSearchParams(location.search);
void Promise.all([
  ready(),
  fetch(params.get('fixture') || './live.json').then(async (response) => {
    if (!response.ok) throw new Error(`Fixture HTTP ${response.status}`);
    return await response.json() as FixtureSnapshot;
  }),
])
  .then(([, snapshot]) => {
    document.title = t('world.title');
    const root = document.getElementById('worldPageContainer');
    const chat = document.querySelector<HTMLElement>('.chat-wrapper');
    if (!root || !chat) return;
    let source: ReturnType<typeof fixtureLive> | null = null;
    const world = mountWorld(root, {
      openConversation: id => { chat.dataset.conversation = id; document.body.dataset.classic = 'requested'; },
      openQuestion: (id, question) => { chat.dataset.conversation = id; chat.dataset.question = question.guidanceId; },
      downloadUrl: id => `#download-${id}`,
      answerPorts: (id, turnId) => source?.answerPorts(id, turnId),
      confirmDefault: (id, guidanceId) => source ? source.confirmDefault(id, guidanceId) : Promise.reject(new Error('No source')),
      dock: (mode: ConversationDock) => { document.body.dataset.conversationDock = mode; },
      classic: () => { document.body.dataset.classic = 'requested'; },
      push: null,
    }, {
      live: onChange => (source = fixtureLive(snapshot, onChange, { scale: Number(params.get('scale') || 0) })),
      now: () => (params.has('now') ? Number(params.get('now')) : Date.now()),
    });
    (window as unknown as { __world: unknown }).__world = {
      report: (team: string) => source?.report(team), grow: (team: string, count: number) => source?.grow(team, count),
      office: () => world.office(), inspect: () => world.inspect(),
      replies: () => source?.replies,
    };
  })
  .catch((error: unknown) => {
    console.error('[WorldPreview] failed to mount preview:', error);
  });
