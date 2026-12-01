"""Fresh synthetic-only specifications for portfolio digest language."""
import importlib
import sys
import types
import unittest

if not hasattr(sys, '_rework_guard'):
    if __name__ == '__main__':
        print('SKIP: synthetic pre-import guard required')
        sys.exit(0)
    raise unittest.SkipTest('synthetic pre-import guard required')

import lib

if lib._SAVED_CONFIG.get('synthetic_marker') != 'server':
    raise RuntimeError('synthetic configuration not loaded')

# The view is real. Its registry/ranking ports are in-memory stubs and are
# never allowed to touch an account, conversation, storage, or network.
ranking = types.ModuleType('lib.router.portfolio.ranking')
ranking.VALUE_UNITS = ()
ranking.rank = ranking.start_blockers = lambda *args, **kwargs: (_ for _ in ()).throw(AssertionError('unexpected port'))
registry = types.ModuleType('lib.router.portfolio.registry')
registry.TERMINAL = ('delivered', 'negative', 'dropped')
registry.RouterPortfolio = lambda *args, **kwargs: (_ for _ in ()).throw(AssertionError('unexpected storage'))
sys.modules[ranking.__name__] = ranking
sys.modules[registry.__name__] = registry
view = importlib.import_module('lib.router.portfolio.view')
messages = importlib.import_module('lib.router.proactive.digest_messages').messages


def portfolio(deferral=None):
    cost = {'modelCny':2, 'gpuHours':1, 'wallHours':3}
    queue = {'queue':'QUEUE_X', 'connection':'CONNECTION_Y', 'gpuCount':2, 'gpuType':'TYPE_Z'}
    op = {'title':'OWNER_TITLE_KEEP', 'projectPath':'/synthetic', 'validation':{'cost':cost, 'gpuQueue':queue},
          'value':{'amount':10, 'probability':.4, 'unit':'UNIT'}, 'approval':{'reason':'OWNER_REASON_KEEP'}}
    running = {**op, 'initiative':{'startedAt':1, 'disposition':'running',
        'promise':{'amount':10,'unit':'UNIT','probability':.4,'dueAt':1000},
        'admission':{'rank':1,'ranked':1,'score':2,'authority':{'kind':'instruction','id':'AUTH'},
                     'resources':{'model':'MODEL_X'}}}}
    rows = [] if deferral is None else [{'opportunity':op,'startBlockers':['owner_approval'],'deferral':deferral}]
    return {'open':rows,'running':[running],'closed':[]}


def render(language, deferral=None):
    view.portfolio_view=lambda owner, arguments, client=None:portfolio(deferral)
    text, counts=view.portfolio_digest(101,client=object(),language=language,usage=lambda *args:None)
    return text,counts


class SyntheticPortfolioLanguage(unittest.TestCase):
    def test_raw_promise_and_weighted_value_have_distinct_labels(self):
        sample={'reason':'start_failed','detail':'OWNER DETAIL KEEP','observedAt':1,'retryAt':None,'observed':{}}
        for lang in ('ja','ko'):
            text,_=render(lang,sample)
            copy=messages(lang)
            self.assertIn(f'{copy["portfolio_expected"]} 4 UNIT',text)
            self.assertIn(f'{copy["portfolio_promise"]}: 10 UNIT (p=0.4)',text)
            self.assertNotIn(f'{copy["portfolio_expected"]}: 10 UNIT',text)
            self.assertIn('OWNER_TITLE_KEEP',text)
            self.assertIn('OWNER_REASON_KEEP',text)

    def test_known_machine_details_follow_language_preserving_identifiers(self):
        examples=[
          {'reason':'model_route_unavailable','detail':'No admissible route serves MODEL_X (missing route, billing stop or exclusion).',
           'observedAt':1,'retryAt':None,'observed':{'model':'MODEL_X','holds':[]}},
          {'reason':'provider_rate_limited','detail':'Every route of MODEL_X is held by its provider (quota, upstream). No provider reset was named; the next review checks again.',
           'observedAt':1,'retryAt':None,'observed':{'model':'MODEL_X','holds':[{'reason':'quota','providerNamed':False},{'reason':'upstream','providerNamed':True}]}},
          {'reason':'gpu_queue_full','detail':'QUEUE_X has fewer than 2 available TYPE_Z(s) now.',
           'observedAt':1,'retryAt':None,'observed':{'queue':'QUEUE_X','gpuCount':2,'rows':[]}},
          {'reason':'gpu_queue_unreadable','detail':'QUEUE_X via CONNECTION_Y: RuntimeError: USER_EXCEPTION_KEEP',
           'observedAt':1,'retryAt':None,'observed':{'queue':'QUEUE_X'}},
          {'reason':'start_failed','detail':'The Project Router did not accept the forwarded request (busy); retry with the same arguments',
           'observedAt':1,'retryAt':None,'observed':{'disposition':'busy','trigger':'TRIGGER_KEEP'}},
        ]
        for language in ('zh','ja','ko','fr','de','ru'):
            for item in examples:
                with self.subTest(language=language,reason=item['reason']):
                    text,_=render(language,item)
                    self.assertNotIn(item['reason'],text)
                    self.assertNotIn(item['detail'],text)
                    if item['reason']=='gpu_queue_unreadable':
                        self.assertIn('RuntimeError: USER_EXCEPTION_KEEP',text)
                    if item['reason'] in ('model_route_unavailable','provider_rate_limited'):
                        self.assertIn('MODEL_X',text)
                    if item['reason'].startswith('gpu_'):
                        self.assertIn('QUEUE_X',text)

    def test_named_reset_and_unknown_provider_causes_are_not_fabricated(self):
        item={'reason':'provider_rate_limited',
              'detail':'Every route of MODEL_X is held by its provider (CUSTOM_CAUSE). The provider named its reset.',
              'observedAt':1,'retryAt':2000,
              'observed':{'model':'MODEL_X','holds':[{'reason':'CUSTOM_CAUSE','providerNamed':True}]}}
        for lang in ('zh','en','ja','ko','fr','de','ru'):
            text,_=render(lang,item)
            copy=messages(lang)
            self.assertIn(copy['portfolio_detail_named'],text)
            self.assertIn('CUSTOM_CAUSE',text)
            self.assertNotIn(copy['portfolio_detail_unnamed'],text)

    def test_inconsistent_or_truncated_details_remain_unmodified(self):
        variants=[
          {'reason':'gpu_queue_full','detail':'QUEUE_X has fewer than 2 available TYPE_Z(s) now.',
           'observedAt':1,'retryAt':None,'observed':{'queue':'OTHER_QUEUE','gpuCount':2}},
          {'reason':'gpu_queue_unreadable','detail':'QUEUE_X via CONNECTION_Y: RuntimeError: '+'x'*1957,
           'observedAt':1,'retryAt':None,'observed':{'queue':'QUEUE_X'}},
          {'reason':'start_failed','detail':'The Project Router did not accept the forwarded request (busy); retry with the same arguments',
           'observedAt':1,'retryAt':None,'observed':{'disposition':'target_missing'}},
        ]
        variants[1]['detail'] = variants[1]['detail'][:2000].ljust(2000, 'x')
        for item in variants:
            with self.subTest(reason=item['reason']):
                text,_=render('zh',item)
                self.assertIn(item['detail'],text)

    def test_unreadable_prefix_requires_matching_reason_and_structured_fields(self):
        prefix='QUEUE_X via CONNECTION_Y: RuntimeError: '
        opaque='USER_EXCEPTION_KEEP\n用户文本: keep exactly'
        variants=[
          {'reason':'gpu_queue_unreadable','detail':prefix+opaque,'observed':{}},
          {'reason':'gpu_queue_unreadable','detail':prefix+opaque,'observed':{'queue':'OTHER_QUEUE'}},
          {'reason':'gpu_queue_unreadable','detail':'QUEUE_X via OTHER_CONNECTION: RuntimeError: '+opaque,
           'observed':{'queue':'QUEUE_X'}},
          {'reason':'gpu_queue_unreadable','detail':'QUEUE_X via CONNECTION_Y: not an exception: '+opaque,
           'observed':{'queue':'QUEUE_X'}},
          {'reason':'gpu_queue_full','detail':prefix+opaque,'observed':{'queue':'QUEUE_X','gpuCount':2}},
        ]
        for item in variants:
            item.update(observedAt=1,retryAt=None)
            with self.subTest(reason=item['reason'],observed=item['observed'],detail=item['detail'][:50]):
                text,_=render('zh',item)
                self.assertIn(item['detail'],text)
        verified={'reason':'gpu_queue_unreadable','detail':prefix+opaque,'observedAt':1,'retryAt':None,
                  'observed':{'queue':'QUEUE_X'}}
        text,_=render('zh',verified)
        self.assertIn('RuntimeError: '+opaque,text)
        self.assertNotIn(prefix+opaque,text)

    def test_unknown_detail_and_dynamic_content_remain_verbatim(self):
        detail='OWNER AUTHORED: No admissible route serves MODEL_X — retain bytes verbatim'
        item={'reason':'model_route_unavailable','detail':detail,'observedAt':1,'retryAt':None,
              'observed':{'model':'MODEL_X','holds':[]}}
        for lang in ('zh','en','ja','ko','fr','de','ru'):
            text,_=render(lang,item)
            self.assertIn(detail,text)
            self.assertIn('OWNER_TITLE_KEEP',text)
            self.assertIn('OWNER_REASON_KEEP',text)

if __name__ == '__main__':
    unittest.main(verbosity=2)
