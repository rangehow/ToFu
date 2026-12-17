/**
 * Responsibility: expose stable composer model-picker services while loading
 * the DOM controller (`./index`) only on the first `toggle(event)`.
 * Entry point: `createLazyModelPicker`.
 * Dependencies: explicit controller ports, type-only contracts from `./index`
 * and `./types`, shared chunk load recovery, and a dynamic import of `./index`
 * (tests may inject the loader at this boundary).
 */

import { offerFeatureLoadRecovery } from '../../core/feature-load-recovery';
import type {
  ModelPickerFailureOptions,
  PopulateModelPickerOptions,
  createModelPicker,
} from './index';
import type {
  ModelPickerPorts,
  PickerGroupMode,
  PickerModel,
  PickerQuickFilter,
} from './types';

export type ModelPickerController = ReturnType<typeof createModelPicker>;

export interface LazyModelPickerController extends Omit<ModelPickerController, 'toggle'> {
  isOpen(): boolean;
  refresh(): void;
  toggle(event?: Event): void;
}

export interface ModelPickerModule {
  createModelPicker(ports: ModelPickerPorts): ModelPickerController;
}

export type ModelPickerLoader = () => Promise<ModelPickerModule>;

// `model-picker` styles live in `02-model-picker-layout.css` (not JS-imported
// CSS), so resetting the pending flight on failure safely allows retries.
const defaultModelPickerLoader: ModelPickerLoader = () => import('./index');

const createNoopEvent = (): Event => ({ stopPropagation() {} }) as Event;

export function createLazyModelPicker(
  ports: ModelPickerPorts,
  loadModule: ModelPickerLoader = defaultModelPickerLoader,
): LazyModelPickerController {
  let activeController: ModelPickerController | null = null;
  let loadPromise: Promise<ModelPickerController | null> | null = null;
  let destroyed = false;
  let pendingOpen = false;
  let pendingEvent: Event | null = null;
  let bufferedPopulate: { models: PickerModel[]; options?: PopulateModelPickerOptions } | null = null;
  let bufferedFailure: ModelPickerFailureOptions | null = null;
  let bufferedGroupMode: PickerGroupMode | null = null;
  let bufferedQuickFilter: PickerQuickFilter | null = null;
  let needsRefresh = false;

  const isWrapperOpen = (): boolean => Boolean(
    ports.document.getElementById('presetWrapper')?.classList.contains('open'),
  );

  const clearBuffers = (): void => {
    bufferedPopulate = null;
    bufferedFailure = null;
    bufferedGroupMode = null;
    bufferedQuickFilter = null;
    needsRefresh = false;
  };

  const replayBufferedState = (controller: ModelPickerController): void => {
    const nextGroupMode = bufferedGroupMode;
    const nextQuickFilter = bufferedQuickFilter;
    const populated = bufferedPopulate;
    const failure = bufferedFailure;
    const shouldRefresh = needsRefresh;
    clearBuffers();

    if (nextGroupMode !== null) controller.setGroupMode(nextGroupMode);
    if (nextQuickFilter !== null) controller.setQuickFilter(nextQuickFilter);
    if (populated !== null) controller.populate(populated.models, populated.options);
    if (failure !== null) controller.showFailure(failure);
    if (shouldRefresh) controller.refreshSelection();
  };

  const ensureLoaded = (): Promise<ModelPickerController | null> => {
    if (destroyed) return Promise.resolve(null);
    if (activeController) return Promise.resolve(activeController);
    if (loadPromise) return loadPromise;

    let pending: Promise<ModelPickerModule>;
    try {
      pending = loadModule();
    } catch (error: unknown) {
      pending = Promise.reject(error);
    }

    const flight = pending
      .then((module) => {
        if (loadPromise === flight) loadPromise = null;
        if (destroyed) return null;
        const controller = module.createModelPicker(ports);
        if (destroyed) {
          controller.destroy();
          return null;
        }
        activeController = controller;
        replayBufferedState(controller);
        if (pendingOpen && !destroyed) {
          const event = pendingEvent ?? createNoopEvent();
          pendingOpen = false;
          pendingEvent = null;
          if (!isWrapperOpen()) controller.toggle(event);
        }
        return controller;
      })
      .catch((error: unknown) => {
        if (loadPromise === flight) loadPromise = null;
        pendingOpen = false;
        pendingEvent = null;
        if (!destroyed) {
          console.warn('[ModelPicker] controller load failed', error);
          offerFeatureLoadRecovery('modelPicker', error);
        }
        return null;
      });
    loadPromise = flight;
    return flight;
  };

  const populate = (models: PickerModel[], options?: PopulateModelPickerOptions): void => {
    if (destroyed || !Array.isArray(models)) return;
    if (activeController) {
      activeController.populate(models, options);
      return;
    }
    bufferedPopulate = { models: models.slice(), options };
    bufferedFailure = null;
  };

  const showFailure = (options: ModelPickerFailureOptions): void => {
    if (destroyed) return;
    if (activeController) {
      activeController.showFailure(options);
      return;
    }
    if (!options.keepCatalog) bufferedPopulate = null;
    bufferedFailure = options;
  };

  const refreshSelection = (): void => {
    if (destroyed) return;
    if (activeController) {
      activeController.refreshSelection();
      return;
    }
    needsRefresh = true;
  };

  const filter = (query: string): number => (
    activeController && !destroyed ? activeController.filter(query) : 0
  );

  const groupMode = (): PickerGroupMode => (
    activeController && !destroyed
      ? activeController.groupMode()
      : (bufferedGroupMode ?? 'by_creator')
  );

  const setGroupMode = (nextMode: PickerGroupMode): void => {
    if (destroyed) return;
    if (activeController) {
      activeController.setGroupMode(nextMode);
      return;
    }
    bufferedGroupMode = nextMode;
  };

  const setQuickFilter = (nextFilter: PickerQuickFilter): void => {
    if (destroyed) return;
    if (activeController) {
      activeController.setQuickFilter(nextFilter);
      return;
    }
    bufferedQuickFilter = nextFilter;
  };

  const closeProvider = (): void => {
    if (!destroyed) activeController?.closeProvider();
  };

  const close = (): void => {
    pendingOpen = false;
    pendingEvent = null;
    if (destroyed) return;
    if (activeController) {
      activeController.close();
      return;
    }
    const wrapper = ports.document.getElementById('presetWrapper');
    if (wrapper?.classList.contains('open')) {
      wrapper.classList.remove('open');
      ports.document.getElementById('presetToggle')?.setAttribute('aria-expanded', 'false');
    }
  };

  const isOpen = (): boolean => Boolean(activeController && isWrapperOpen());

  const toggle = (event?: Event): void => {
    if (destroyed) {
      event?.stopPropagation?.();
      return;
    }
    if (activeController) {
      activeController.toggle(event ?? createNoopEvent());
      return;
    }
    event?.stopPropagation?.();
    if (loadPromise) {
      pendingOpen = !pendingOpen;
      pendingEvent = pendingOpen ? (event ?? null) : null;
      return;
    }
    pendingOpen = true;
    pendingEvent = event ?? null;
    void ensureLoaded();
  };

  const destroy = (): void => {
    if (destroyed) return;
    destroyed = true;
    pendingOpen = false;
    pendingEvent = null;
    loadPromise = null;
    clearBuffers();
    activeController?.destroy();
    activeController = null;
  };

  return Object.freeze({
    populate,
    showFailure,
    refreshSelection,
    refresh: refreshSelection,
    filter,
    groupMode,
    setGroupMode,
    setQuickFilter,
    closeProvider,
    close,
    isOpen,
    toggle,
    destroy,
  });
}
