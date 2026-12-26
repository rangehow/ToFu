/**
 * Lazy-loaded HTML markup for Settings tab panels.
 *
 * Problem: Inlining all 28 settings panels on `GET /` added ~112 KB of dormant
 * HTML to every cold page boot even when the user never opened Settings.
 * Decision: Keep `knowledge` server-injected (needed directly by `#/knowledge`
 * without loading the Settings chunk) and bundle the remaining 28 authored
 * `frontend/src/settings-panels/*.html` fragments exclusively inside the lazy
 * `settings` chunk, splicing them into `<template data-settings-panel="...">`
 * slots on first `ensureSettingsModalMounted()`.
 */
import accessHtml from '../../settings-panels/access.html?raw';
import advancedHtml from '../../settings-panels/advanced.html?raw';
import apiHtml from '../../settings-panels/api.html?raw';
import clientsHtml from '../../settings-panels/clients.html?raw';
import databaseHtml from '../../settings-panels/database.html?raw';
import devicesHtml from '../../settings-panels/devices.html?raw';
import editionHtml from '../../settings-panels/edition.html?raw';
import feishuHtml from '../../settings-panels/feishu.html?raw';
import generalHtml from '../../settings-panels/general.html?raw';
import githubHtml from '../../settings-panels/github.html?raw';
import integrationsHtml from '../../settings-panels/integrations.html?raw';
import mcpHtml from '../../settings-panels/mcp.html?raw';
import messagingHtml from '../../settings-panels/messaging.html?raw';
import modelsHtml from '../../settings-panels/models.html?raw';
import networkHtml from '../../settings-panels/network.html?raw';
import oauthHtml from '../../settings-panels/oauth.html?raw';
import preferencesHtml from '../../settings-panels/preferences.html?raw';
import presetHtml from '../../settings-panels/preset.html?raw';
import qqHtml from '../../settings-panels/qq.html?raw';
import searchHtml from '../../settings-panels/search.html?raw';
import skillsHtml from '../../settings-panels/skills.html?raw';
import speechHtml from '../../settings-panels/speech.html?raw';
import telegramHtml from '../../settings-panels/telegram.html?raw';
import toolsHtml from '../../settings-panels/tools.html?raw';
import translateHtml from '../../settings-panels/translate.html?raw';
import webhookHtml from '../../settings-panels/webhook.html?raw';
import wechatHtml from '../../settings-panels/wechat.html?raw';
import wecomHtml from '../../settings-panels/wecom.html?raw';

export const SETTINGS_PANEL_FRAGMENTS: Readonly<Record<string, string>> = {
  access: accessHtml,
  advanced: advancedHtml,
  api: apiHtml,
  clients: clientsHtml,
  database: databaseHtml,
  devices: devicesHtml,
  edition: editionHtml,
  feishu: feishuHtml,
  general: generalHtml,
  github: githubHtml,
  integrations: integrationsHtml,
  mcp: mcpHtml,
  messaging: messagingHtml,
  models: modelsHtml,
  network: networkHtml,
  oauth: oauthHtml,
  preferences: preferencesHtml,
  preset: presetHtml,
  qq: qqHtml,
  search: searchHtml,
  skills: skillsHtml,
  speech: speechHtml,
  telegram: telegramHtml,
  tools: toolsHtml,
  translate: translateHtml,
  webhook: webhookHtml,
  wechat: wechatHtml,
  wecom: wecomHtml,
};
