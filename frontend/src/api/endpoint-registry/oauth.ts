/** oauth endpoint facade. Owns wire paths and projections; transport/retry policy arrives through explicit ports. */
import type { EndpointPorts, JsonObject } from './contracts';
import type {RequestOptions} from '../transport';

export type AntigravityState = 'unsupported' | 'missing_cli' | 'login_required' | 'ready' | 'unavailable';
export interface AntigravityModel { id: string; name: string; }
export interface AntigravityAccount { account_id: string; verified_at: number; }
export interface AntigravityQuota {
  source: 'provider_api'; status: 'unavailable'; reason: string;
}
export interface AntigravityStatus {
  state: AntigravityState;
  browser_login_available?: boolean;
  /** The signed-in CLI session's own catalog, present only on 'ready'. */
  models?: AntigravityModel[];
  /** Host-profile binding recorded by /verify; the Google token is never sent. */
  account?: AntigravityAccount;
  quota?: AntigravityQuota;
}
/** Result of installing the verified Google release on the Tofu host. */
export interface AntigravityInstallResult {
  provider: string;
  status: 'installed' | 'already' | 'unsupported' | 'failed';
  executable?: string;
  version?: string;
  reason?: string;
}
const ANTIGRAVITY_PATH = '/api/v4/oauth/antigravity';
export interface OpencodeModel { id: string; name: string; free?: boolean; }
export type OpencodeState = 'unsupported' | 'missing_cli' | 'login_required' | 'ready' | 'unavailable';
export interface OpencodeStatus {
  state: OpencodeState;
  models?: OpencodeModel[];
  engineReady?: boolean;
}
export interface OpencodeInstallResult {
  provider: string;
  status: 'installed' | 'already' | 'unsupported' | 'failed';
  executable?: string;
  version?: string;
  reason?: string;
}
const OPENCODE_PATH = '/api/v4/oauth/opencode';
const EXTERNAL_CLIS_PATH = '/api/v4/oauth/external-clis';
const EXTERNAL_CLIS_PROBE_PATH = '/api/v4/oauth/external-clis/probe';

export type ExternalCliState =
  | 'unsupported'
  | 'missing_cli'
  | 'installed_unprobed'
  | 'login_required'
  | 'ready'
  | 'unavailable';

export interface ExternalCliModel {
  id: string;
  name: string;
  free?: boolean;
}

export interface ExternalCliEntry {
  driver: string;
  subscription: string;
  provider_id: string;
  label: string;
  brand: string;
  protocol: string;
  executable: string;
  executable_path?: string;
  installed: boolean;
  state: ExternalCliState;
  has_free_or_cli_quota?: boolean;
  requires_verified_account?: boolean;
  supports_mode_c?: boolean;
  install_command?: string;
  docs_url?: string;
  models?: ExternalCliModel[];
  model_count?: number;
  cached_at?: number | null;
  engineReady?: boolean;
  issue?: string;
  synced?: boolean;
}

export interface ExternalClisInventory {
  supported: boolean;
  mode_c_ready: boolean;
  engine_ready: boolean;
  clis: ExternalCliEntry[];
}

export function createOauthEndpoints(ports: EndpointPorts) {
  const { request, get, post } = ports;
  const oauth = {
    status:      (options: Pick<RequestOptions, 'signal' | 'query'> = {}) => get('/api/v4/oauth/status', { ...options, onError: 'null' }),
    antigravityStatus: (options: Pick<RequestOptions, 'signal' | 'query'>) => get<AntigravityStatus>(ANTIGRAVITY_PATH, options),
    opencodeStatus: (options: Pick<RequestOptions, 'signal' | 'query'>) => get<OpencodeStatus>(OPENCODE_PATH, options),
    opencodeInstall: (options: Pick<RequestOptions, 'signal'> = {}) =>
      post<OpencodeInstallResult>(`${OPENCODE_PATH}/install`, undefined, {timeout: 900_000, ...options}),
    externalClisStatus: (options: Pick<RequestOptions, 'signal' | 'query'> = {}) =>
      get<ExternalClisInventory>(EXTERNAL_CLIS_PATH, options),
    externalCliProbe: (
      target: string,
      options: Pick<RequestOptions, 'signal'> & {refresh?: boolean} = {},
    ) => {
      const {refresh = true, ...rest} = options;
      return post<ExternalCliEntry>(EXTERNAL_CLIS_PROBE_PATH, {target, refresh}, {timeout: 120_000, ...rest});
    },
    antigravityLogin: (options: Pick<RequestOptions, 'signal'>) =>
      post<AntigravityStatus>(`${ANTIGRAVITY_PATH}/login`, undefined, options),
    antigravityVerify: (options: Pick<RequestOptions, 'signal'>) =>
      post<AntigravityStatus>(`${ANTIGRAVITY_PATH}/verify`, undefined, options),
    antigravityLogout: (options: Pick<RequestOptions, 'signal'>) =>
      post<AntigravityStatus>(`${ANTIGRAVITY_PATH}/logout`, undefined, options),
    antigravityInstall: (options: Pick<RequestOptions, 'signal'> = {}) =>
      post<AntigravityInstallResult>(`${ANTIGRAVITY_PATH}/install`, undefined, {timeout: 900_000, ...options}),
    loginPost:   (provider: string, preferConsole: boolean) =>
      post<Response | null>('/api/oauth/login',
           preferConsole ? { provider, prefer_console: true } : { provider },
           { onError: 'null', parse: 'response' }),
    loginGet:    (provider: string, preferConsole: boolean) =>
      request<Response | null>('/api/oauth/login',
              { method: 'GET',
                query: preferConsole ? { provider, prefer_console: '1' } : { provider },
                parse: 'response', onError: 'null' }),
    logoutPost:  (provider: string)         => post<Response | null>('/api/oauth/logout', { provider }, { onError: 'null', parse: 'response' }),
    logoutGet:   (provider: string)         =>
      request<Response | null>('/api/oauth/logout',
              { method: 'GET', query: { provider }, parse: 'response', onError: 'null' }),
    callbackPost: (body: JsonObject)            => post<Response | null>('/api/oauth/callback', body, { onError: 'null', parse: 'response' }),
    storeToken:  (provider: string, token: string)  => post<Response | null>('/api/oauth/store-token', { provider, token }, { onError: 'null', parse: 'response' }),
    callbackGet:  (queryString: string)     =>
      // queryString is a pre-encoded "k=v&k2=v2" string — we hand it off raw
      // because the legacy code did the same. Future cleanup can switch to
      // a structured object.
      request<Response | null>('/api/oauth/callback' + (queryString ? '?' + queryString : ''),
              { method: 'GET', parse: 'response', onError: 'null' }),
    deviceLoginPost: (provider: string)     => post<Response | null>('/api/v4/oauth/device-login', { provider }, { onError: 'null', parse: 'response' }),
    deviceLoginGet:  (provider: string)     =>
      request<Response | null>('/api/v4/oauth/device-login',
              { method: 'GET', query: { provider }, parse: 'response', onError: 'null' }),
    resetOfferConsume: ()           => post<Response | null>('/api/v4/oauth/reset-offer/consume', {}, { onError: 'null', parse: 'response' }),
    egressAgentGet: ()              => get('/api/v4/oauth/egress-agent', { onError: 'null' }),
    // CatPaw (Credit Hub) one-click local import — not OAuth; the CLI's
    // fixed loopback config is the only credential issuer.
    catpawImportStatus: ()          => get('/api/v4/providers/catpaw/local-import', { onError: 'null' }),
    catpawImportApply: ()           => post<Response | null>('/api/v4/providers/catpaw/local-import', {}, { onError: 'null', parse: 'response' }),
    catpawImportLogin: ()           => post('/api/v4/providers/catpaw/local-import/login', {}, { onError: 'null' }),
    egressAgentSet: (agentId: string)       => post<Response | null>('/api/v4/oauth/egress-agent', { agent_id: agentId }, { onError: 'null', parse: 'response' }),
  };
  return oauth;
}
