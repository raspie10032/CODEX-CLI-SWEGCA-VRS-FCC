#!/usr/bin/env python3
# Builds the ChatGPT desktop 26.1218 (rspack chunks) patched app.asar + webview.asar with the three hand patches carried over from 26.1120:
#   patch 1  floating quick chat removed (x=v&&!b -> x=false, same one-token change as before)
#   patch 2  lazy history: opening a stored local chat reads only the first page of turns
#   patch 3  deferred details: first page is read as turn summaries, "show work details" loads the rest
# Every replacement must match exactly once. Minified names are captured from the code by regex wherever the
# same patch has to be applied to both manager copies (renderer chunk and app-server-host utility process).
#
# usage: build.py STOCK_RESOURCES OUT_APP.asar OUT_WEB.asar [--identity]
#   --identity  rewrite the archive with no changes (layout self test: output must equal the source byte for byte)
import hashlib
import json
import re
import shutil
import struct
import subprocess
import sys
from pathlib import Path

from asar_lib import members, read_index
from m import modmap

ROOT = Path(__file__).resolve().parent
RES = Path(sys.argv[1])
SOURCE_APP = RES / 'app.asar'          # main process + app-server-host utility process chunks
SOURCE_WEB = RES / 'webview.asar'      # renderer chunks (26.1209 moved them out of app.asar)
NODE = shutil.which('node') or 'node'
WORK = ROOT / 'check-js'
MODEL_SETTINGS_COUNT = 1
FLOAT_COPIES = 3


def replace(source, old, new):
    count = source.count(old)
    if count != 1:
        raise ValueError(f'Expected one instance of {old[:160]!r}, got {count}')
    return source.replace(old, new, 1)


def sub_once(source, pattern, repl, flags=0):
    """Regex replacement that must match exactly once; repl is a function of the match."""
    matches = list(re.finditer(pattern, source, flags))
    if len(matches) != 1:
        raise ValueError(f'Expected one match of {pattern[:160]!r}, got {len(matches)}')
    m = matches[0]
    return source[:m.start()] + repl(m) + source[m.end():]


def extract(t, start):
    """Source text of the function/method starting at `start` (parameter list, then a brace-balanced body)."""
    k = t.find('(', start)
    kb = t.find('{', start)
    if 0 <= k < kb:
        dd = 0
        q = k
        while True:
            if t[q] == '(':
                dd += 1
            elif t[q] == ')':
                dd -= 1
                if dd == 0:
                    break
            q += 1
        i = t.index('{', q)
    else:
        i = kb
    d = 0
    j = i
    instr = None
    while True:
        c = t[j]
        if instr:
            if c == '\\':
                j += 1
            elif c == instr:
                instr = None
        else:
            if c in '"\'`':
                instr = c
            elif c == '{':
                d += 1
            elif c == '}':
                d -= 1
                if d == 0:
                    break
        j += 1
    return t[start:j + 1]


def within(source, start_pattern, edit, max_len=80000):
    """Apply edit(span) to the one function whose text starts at the single match of start_pattern."""
    matches = list(re.finditer(start_pattern, source))
    if len(matches) != 1:
        raise ValueError(f'Expected one function start {start_pattern[:120]!r}, got {len(matches)}')
    start = matches[0].start()
    span = extract(source, start)
    assert len(span) < max_len, (start_pattern, len(span))
    new = edit(span)
    return source[:start] + new + source[start + len(span):]


def module_spans(source):
    probe = WORK / 'modmap.mjs'
    probe.write_text(source, encoding='utf-8')
    return modmap.__wrapped__(str(probe))


def in_module(source, key, edit):
    """Apply edit() to the text of exactly one webpack module of a chunk (rspack output: many modules per file)."""
    span = module_spans(source)[key]
    assert span, ('module not located', key)
    a, b = span
    return source[:a] + edit(source[a:b]) + source[b:]


def module_of(source, pattern):
    """Key of the module holding the single match of pattern."""
    matches = list(re.finditer(pattern, source))
    assert len(matches) == 1, (pattern, len(matches))
    keys = [k for k, v in module_spans(source).items() if v and v[0] <= matches[0].start() < v[1]]
    assert len(keys) == 1, (pattern, keys)
    return keys[0]


# ---------------------------------------------------------------- patch 1
FLOAT_WRAPPER = re.compile(
    r'function [\w$]+\(e\)\{let [\w$,]+=\(0,[\w$]+\.c\)\(8\),\{surfaceOwner:[\w$]+,paneBody:[\w$]+\}=e.*?:null\}')
FLOAT_OLD = re.compile(r'(?<![\w$])([\w$]+)=([\w$]+)&&!([\w$]+);')


def patch_float(source):
    found = []
    for m in FLOAT_WRAPPER.finditer(source):
        g = m.group()
        if (g.count('name:"chatgpt.quick-chat"') == 2 and len(FLOAT_OLD.findall(g)) == 1
                and 'useLayoutEffect' in g and len(g) < 1000):
            found.append(m)
    if len(found) != 1:
        raise ValueError(f'Ambiguous floating wrapper: {len(found)}')
    m = found[0]
    new = FLOAT_OLD.sub(lambda mm: f'{mm.group(1)}=false;', m.group(), count=1)
    return source[:m.start()] + new + source[m.end():]


# ---------------------------------------------------------------- patch 2 + 3: the conversation manager copies
COMPOSER_OLD = ('collaborationModeState:e=>null==e?null:{collaborationMode:e.latestCollaborationMode,'
                'resumeState:e.resumeState}')
COMPOSER_NEW = ('collaborationModeState:e=>null==e?null:{collaborationMode:e.latestCollaborationMode,'
                'resumeState:e.resumeState,storedHistoryReady:e.localHistoryPreviewAt!=null}')

HELPERS = r'''
async function ensureStoredLocalChatFirstPage(manager, threadId, state) {
  if (state.localHistoryPreviewAt != null) return true;
  if (manager.getHostId() !== "local" || state.resumeState !== "needs_resume" ||
      state.threadAccess === "shared" || state.sideConversation ||
      !manager.supportsPaginatedThreadHistory()) return false;

  await manager.resumeConversation({
    intent: "open", conversationId: threadId, model: null, reasoningEffort: null,
    workspaceRoots: [state.cwd || "/"], collaborationMode: state.latestCollaborationMode,
  });
  return manager.getConversation(threadId)?.localHistoryPreviewAt != null;
}

async function readStoredLocalTurnSummaries(request, threadId, options = {}) {
  const response = await request("thread/turns/list", {
    threadId,
    cursor: options.cursor ?? null,
    limit: options.limit ?? 5,
    itemsView: "summary",
    sortDirection: options.sortDirection ?? "desc",
  }, options.requestOptions);
  const itemsPaginationByTurnId = Object.fromEntries(
    response.data.filter(turn => turn.itemsView !== "full").map(turn => [
      turn.id,
      {
        deferredLocalDetails: true,
        olderCursor: null,
        isLoadingOlder: false,
        hasLoadedOldest: false,
        summaryItemIds: turn.items.map(item => item.id),
      },
    ]),
  );
  return {response, itemsPaginationByTurnId};
}

async function readStoredLocalChat(manager, threadId, workspaceRoots, policy, isCurrent, trace) {
  const options = {priority: "interactive", source: "thread_hydration", timeoutMs: 30000, trace};
  const {thread} = await manager.readThread(threadId, {includeTurns: false, requestOptions: options});
  if (!isCurrent() || thread.status.type !== "notLoaded" ||
      thread.historyMode !== "paginated" || thread.ephemeral ||
      __N1__(thread.threadStartKind, thread.threadSource) ||
      manager.hasLocalHistorySubscription(threadId)) {
    return false;
  }

  const current = manager.getConversation(threadId);
  if (current?.localHistoryPreviewAt === thread.updatedAt && current.turnsPagination != null) {
    return true;
  }

  const page = await readStoredLocalTurnSummaries(
    manager.sendRequest.bind(manager), threadId, {requestOptions: options},
  );
  if (!isCurrent() || manager.hasLocalHistorySubscription(threadId) ||
      page.response.data.length === 0 || page.response.data[0]?.status === "inProgress") {
    return false;
  }

  manager.threadStore.upsertRecentConversationState(threadId, thread);
  if (thread.model) {
    manager.updateConversationState(threadId, (state) => {
      if (!state.latestCollaborationMode.settings.model) {
        state.latestCollaborationMode = {
          ...state.latestCollaborationMode,
          settings: {
            ...state.latestCollaborationMode.settings,
            model: thread.model,
            reasoning_effort: thread.reasoningEffort ?? null,
          },
        };
      }
    });
  }
  await __APPLY__(manager, {
    conversationId: threadId, isCurrentResumeAttempt: isCurrent,
    mapThreadTurns: policy.mapThreadTurns, thread, turnMergePolicy: policy.turnMergePolicy,
    workspaceRoots, storedPage: page,
  });
  manager.ensureRecentConversationId(threadId);
  return true;
}

async function tryReadStoredLocalChat(manager, threadId, workspaceRoots, policy, isCurrent, trace) {
  try {
    return await readStoredLocalChat(manager, threadId, workspaceRoots, policy, isCurrent, trace);
  } catch (error) {
    manager.logger.warning("Failed to read the first page of stored thread history", {
      safe: {conversationId: threadId},
      sensitive: {error},
    });
    return false;
  }
}
'''

APPLY_HEADER = re.compile(
    r'async function ([\w$]+)\(([\w$]+),\{conversationId:([\w$]+),opening:([\w$]+),(?:readTurnMetadata:[\w$]+,)?recent:([\w$]+)=!1,'
    r'sendRequest:([\w$]+)=[\w$]+\.sendRequest\.bind\([\w$]+\),isCurrentResumeAttempt:([\w$]+),'
    r'mapThreadTurns:([\w$]+),requestOptions:([\w$]+),thread:([\w$]+),turnMergePolicy:([\w$]+),workspaceRoots:([\w$]+)\}\)\{')
RESUME_HEADER = re.compile(
    r'async function\(\{manager:([\w$]+),hostMode:[\w$]+,threadRecognition:[\w$]+,workspace:[\w$]+,params:([\w$]+),product:[\w$]+,'
    r'historyPolicy:([\w$]+),source:([\w$]+),onRecoveryDetached:[\w$]+,onInitialTitleRequested:[\w$]+,canAcquireOwnership:[\w$]+,'
    r'isCurrentResumeAttempt:([\w$]+),setHydrationCleanup:[\w$]+,schedule:[\w$]+\}\)')


def patch_manager(source, ensure_first_page=True):
    """Patch 2 and 3 for one conversation-manager copy. Names are captured, not hard coded."""
    source = replace(source, COMPOSER_OLD, COMPOSER_NEW)

    # aeon check used by the resume function: threadIsAeon:null==L.threadStartKind&&..?void 0:eu.N(L.threadStartKind,..)
    n1 = re.search(r'threadIsAeon:null==[\w$]+\.threadStartKind&&null==[\w$]+\.threadSource\?void 0:([\w$]+\.[\w$]+)\([\w$]+\.threadStartKind,[\w$]+\.threadSource\)', source)
    assert n1, 'aeon check not found'
    n1 = n1.group(1)

    # --- apply function (first page -> conversation state)
    ah = list(APPLY_HEADER.finditer(source))
    assert len(ah) == 1, len(ah)
    ah = ah[0]
    apply_name = ah.group(1)

    # helper functions are inserted right before the apply function
    helpers = HELPERS.replace('__N1__', n1).replace('__APPLY__', apply_name)
    source = source[:ah.start()] + helpers + source[ah.start():]
    ah = list(APPLY_HEADER.finditer(source))
    assert len(ah) == 1
    ah = ah[0]
    mgr, conv, opening, cur, mapturns, reqopts, thr, policy, roots = (ah.group(i) for i in (2, 3, 4, 7, 8, 9, 10, 11, 12))

    old_header = ah.group()
    new_header = old_header.replace(f'workspaceRoots:{roots}}}){{', f'workspaceRoots:{roots},storedPage}}){{')
    assert new_header != old_header

    def edit_apply(span):
        span = replace(span, old_header, new_header)
        span = sub_once(span, rf'([\w$]+)=({mgr})\.supportsThreadTimeline\(\)\?await ([\w$]+)\(',
                        lambda m: f'{m.group(1)}=storedPage?storedPage:{m.group(2)}.supportsThreadTimeline()?await {m.group(3)}(')
        span = sub_once(span, r'([\w$]+)\.turnsPagination=\{source:([\w$]+)\.source,olderCursor:',
                        lambda m: f'storedPage&&({m.group(1)}.localHistoryPreviewAt={thr}.updatedAt),'
                                  f'{m.group(1)}.turnsPagination={{source:{m.group(2)}.source,olderCursor:')
        return span
    source = within(source, re.escape(old_header), edit_apply)

    # --- ensureConversationFirstPage: a stored local chat counts as having its first page
    # (renderer copy only: the app-server-host chunk has no ensureConversationFirstPage)
    if ensure_first_page:
        source = sub_once(
            source,
            r'([\w$]+)=([\w$]+)\.getConversation\(e\)\),null!=\1&&\((?="resumed"===\1\.resumeState)',
            lambda m: m.group() + f'await ensureStoredLocalChatFirstPage({m.group(2)},e,{m.group(1)})||')

    # --- resume function: early return with the stored first page
    def edit_resume(span):
        h = RESUME_HEADER.match(span)
        assert h, 'resume header'
        manager, params, policy_, src, cur_ = h.groups()
        d = re.search(rf'\{{conversationId:([\w$]+),model:[\w$]+,serviceTier:[\w$]+,reasoningEffort:[\w$]+,workspaceRoots:([\w$]+),permissions:[\w$]+,'
                      rf'collaborationMode:[\w$]+,showThreadGoalResumeConfirmation:[\w$]+,trace:([\w$]+)\}}={params},([\w$]+)={manager}\.getConversation\(\1\),'
                      rf'([\w$]+)={manager}\.getHostId\(\)', span)
        assert d, 'resume destructuring'
        cid, wroots, trace, convv, hostv = d.groups()
        g = re.search(rf'let [\w$]+=[\w$]+===[\w$]+\.[\w$]+,[\w$]+={manager}\.isCloudHost,([\w$]+)=!{manager}\.hasLocalHistorySubscription\({cid}\),', span)
        assert g, 'detached flag'
        detached = g.group(1)
        b = re.search(rf'let ([\w$]+)={manager}\.needsMcpRegistrationResume\({cid}\)\?{convv}\.missingMcpServer:void 0;', span)
        assert b, 'mcp registration flag'
        mcp = b.group(1)
        anchor = re.search(rf'let ([\w$]+)={convv},([\w$]+)=[\w$]+\|\|[\w$]+\|\|{manager}\.useTailHydration\(\),', span)
        assert anchor and span.count(anchor.group()) == 1, 'tail hydration anchor'
        block = (
            f'if ("open"==={src} && {hostv}==="local" && !{manager}.settings.isBrowserRuntime && {detached} && null=={mcp} &&\n'
            f'    {convv}.resumeState==="needs_resume" && {convv}.threadAccess!=="shared" &&\n'
            f'    {params}.threadAccess!=="shared" && {params}.sideConversation==null && !{convv}.sideConversation &&\n'
            f'    {manager}.supportsPaginatedThreadHistory() && await tryReadStoredLocalChat({manager},{cid},{wroots},{policy_},{cur_},{trace}))\n'
            f'  return {{status:"ready"}};\n'
            f'if (!{cur_}()) return {{status:"not-ready",reason:"canceled"}};\n'
            f'{convv}={manager}.getConversation({cid})??{convv};\n')
        span = span.replace(anchor.group(), block + anchor.group(), 1)
        # a real resume ends the preview
        span = sub_once(span, r'(?<![\w$])([\w$]+)\|\|\(([\w$]+)\.resumeState="resumed"\)(?=,null!=([\w$]+)&&\2\.missingMcpServer===\3)',
                        lambda m: f'{m.group(1)}||(delete {m.group(2)}.localHistoryPreviewAt,{m.group(2)}.resumeState="resumed")')
        span = sub_once(span, r'"resuming"===([\w$]+)\.resumeState&&\(\1\.resumeState="resumed"\)',
                        lambda m: f'"resuming"==={m.group(1)}.resumeState&&(delete {m.group(1)}.localHistoryPreviewAt,{m.group(1)}.resumeState="resumed")')
        return span
    source = within(source, RESUME_HEADER.pattern, edit_resume)

    # --- readiness helper used by the history preview: a stored first page is "provided"
    source = sub_once(source, r':([\w$]+)\?\.providerBlock!=null&&null!=\1\.turnsPagination\}',
                      lambda m: f':({m.group(1)}?.providerBlock!=null||{m.group(1)}?.localHistoryPreviewAt!=null)&&null!={m.group(1)}.turnsPagination}}')

    # --- older pages of a stored chat go through the bounded-history branch
    source = sub_once(source, r'\(this\.client\.isCloudHost\|\|([\w$]+)\?\.boundedCloudHistory===!0\)&&\(\1\?\.turnHistory!=null',
                      lambda m: f'(this.client.isCloudHost||{m.group(1)}?.boundedCloudHistory===!0||{m.group(1)}?.localHistoryPreviewAt!=null)&&({m.group(1)}?.turnHistory!=null')

    # --- readThreadTurnsPage: full item pages of a stored chat use the 60 item limit; older summary pages are deferred ones
    source = sub_once(
        source,
        r'\(null!=([\w$]+)\.paginatedHistory\|\|"resuming"===\1\.resumeState\)\?([\w$.]+\([\w$]+,\{sendRequest:.{0,260}?deferOutput:[^{}]{0,120}?void 0\},)this\.client\.getConversationTurnItemLimit\(([\w$]+)\)',
        lambda m: (f'(null!={m.group(1)}.paginatedHistory||"resuming"==={m.group(1)}.resumeState||null!={m.group(1)}.localHistoryPreviewAt)?{m.group(2)}'
                   f'null!={m.group(1)}.localHistoryPreviewAt?60:this.client.getConversationTurnItemLimit({m.group(3)})'))
    source = sub_once(
        source,
        r'([\w$]+)=([\w$]+)\(([\w$]+)\);if\("timeline"===([\w$]+)\.source\)return ([\w$]+)\(([\w$]+),([\w$]+),([\w$]+),([\w$]+),\4\.requestOptions\);',
        lambda m: m.group() + (
            f'\n        if ({m.group(1)}?.localHistoryPreviewAt != null && {m.group(4)}.cursor != null &&\n'
            f'            ({m.group(4)}.itemsView == null || {m.group(4)}.itemsView === "summary")) {{\n'
            f'          return readStoredLocalTurnSummaries({m.group(7)}, {m.group(8)}, {m.group(4)});\n'
            f'        }}\n'))

    # --- boundary pages of a stored chat are summary pages
    source = sub_once(
        source,
        r'(?<![\w$])([\w$]+)=([\w$]+)\?\.boundedCloudHistory===!0;(return \1&&\2\.turnsPagination\?\.isLoadingOlder\?"stale":.{0,200}?itemsView:)\1(\?"summary":void 0,onHistoryPage:)',
        lambda m: f'{m.group(1)}={m.group(2)}?.boundedCloudHistory===!0;{m.group(3)}{m.group(1)}||{m.group(2)}?.localHistoryPreviewAt!=null{m.group(4)}')

    # --- partial item pages never target deferred turns
    source = sub_once(source, r'([\w$]+)\.itemsPagination\?\.hasLoadedOldest===!1\?\[\1\.turnId\]:\[\]',
                      lambda m: f'{m.group(1)}.itemsPagination?.hasLoadedOldest===!1&&!{m.group(1)}.itemsPagination.deferredLocalDetails?[{m.group(1)}.turnId]:[]')

    # --- loading the items of one turn
    def edit_turn_items(span):
        sig = re.match(r'async loadTurnItemsInner\(([\w$]+),([\w$]+),([\w$]+),([\w$]+),([\w$]+)=!1\)\{', span)
        assert sig, 'loadTurnItemsInner signature'
        full = sig.group(2)
        pag = re.search(r'([\w$]+)=([\w$]+)\?\.itemsPagination;if\(!this\.ownsLoad\([\w$]+\)', span)
        assert pag, 'pagination variable'
        pg = pag.group(1)
        span = sub_once(span, rf'\|\|{pg}\.hasLoadedOldest&&null=={pg}\.metadataItemIds\)return;(?=let [\w$]+="asc"===)',
                        lambda m: m.group()[:-len(')return;')] + f'||!{full}&&{pg}.deferredLocalDetails)return;')
        span = sub_once(span, rf'\|\|({full})&&!this\.client\.isCloudHost&&((?:[\w$]+\.)?[\w$]+\([\w$]+\?\.threadStartKind,[\w$]+\?\.threadSource\))\?new Map:null',
                        lambda m: f'||{m.group(1)}&&!this.client.isCloudHost&&({pg}.deferredLocalDetails||{m.group(2)})?new Map:null')
        span = sub_once(span, r',null!=([\w$]+)\?98:100,([\w$]+)\);if\(',
                        lambda m: f',{pg}.deferredLocalDetails?50:null!={m.group(1)}?98:100,{m.group(2)});if(')
        span = sub_once(span, r'summaryItemIds:void 0,showSummaryDuringResume:void 0,olderCursor:',
                        lambda m: 'summaryItemIds:void 0,showSummaryDuringResume:void 0,deferredLocalDetails:void 0,olderCursor:')
        return span
    source = within(source, r'async loadTurnItemsInner\(', edit_turn_items)

    source = sub_once(
        source,
        r'async loadOlderConversationTurnsPage\(([\w$]+),\{turnId:([\w$]+),sortDirection:([\w$]+),onHistoryPage:([\w$]+),\.\.\.([\w$]+)\}=\{\}\)\{if\(null!=\2\)return this\.itemPagination\.loadTurnItems\(\1,\2,!1,\5,!1,\3\);',
        lambda m: (f'async loadOlderConversationTurnsPage({m.group(1)},{{turnId:{m.group(2)},sortDirection:{m.group(3)},onHistoryPage:{m.group(4)},loadStoredDetails:storedDetails,...{m.group(5)}}}={{}}){{'
                   f'if(null!={m.group(2)})return this.itemPagination.loadTurnItems({m.group(1)},{m.group(2)},storedDetails===!0,'
                   f'storedDetails===!0?{{...{m.group(5)},priority:"interactive",source:"thread_hydration"}}:{m.group(5)},!1,{m.group(3)});'))
    return source


def edit_last_user_turn(source):
    """editLastUserTurn needs the history attached: resume a stored first-page chat first."""
    head = re.search(r'async editLastUserTurn\(([\w$]+),([\w$]+),([\w$]+)\)\{if\(this\.isCloudHost\)throw Error\("Message editing is unavailable for this thread\."\);(?=return await async function)', source)
    assert head and source.count(head.group()) == 1, 'editLastUserTurn head'
    # the error class of the resume path closest to editLastUserTurn (same module)
    uses = list(re.finditer(r'"not-ready"===[\w$]+\.status\)throw new ([\w$]+\.u)\([\w$]+\)', source))
    assert uses, 'not-ready error class'
    err = min(uses, key=lambda m: abs(m.start() - head.start())).group(1)
    a, b = 0, len(source)          # the app-server-host bundle is one scope
    if '__webpack_modules__' in source:
        a, b = module_spans(source)[module_of(source, re.escape(head.group()))]
    assert {m.group(1) for m in uses if a <= m.start() < b} == {err}, 'error class differs inside the module'
    cid = head.group(1)
    block = (f'const state=this.getConversation({cid});\n'
             f'if(state?.localHistoryPreviewAt!=null && !this.hasLocalHistorySubscription({cid})){{\n'
             f'  const resumed=await this.resumeConversation({{intent:"view",conversationId:{cid},model:null,reasoningEffort:null,\n'
             '    workspaceRoots:[state.cwd??"/"],collaborationMode:state.latestCollaborationMode});\n'
             f'  if(resumed.status==="not-ready") throw new {err}(resumed);\n'
             '}\n')
    return source.replace(head.group(), head.group() + block, 1)


META_OLD = 'resumeState:e.resumeState,ephemeral:e.ephemeral,threadAccess:e.threadAccess,historyComplete:'
META_NEW = ('resumeState:null!=e.localHistoryPreviewAt?"resumed":e.resumeState,'
            'ephemeral:e.ephemeral,threadAccess:e.threadAccess,historyComplete:')


def stored_meta(source):
    return replace(source, META_OLD, META_NEW)


def export_os(body):
    """qFGj (selector module): export the per-thread collaborationModeState selector as `os`."""
    z = re.search(r'\bz:\(\)=>([\w$]+),', body)
    assert z and len(re.findall(r'\bz:\(\)=>', body)) == 1, 'jj-equivalent export'
    inner = re.search(rf'(?<![\w$]){re.escape(z.group(1))}=[\w$]+\.[\w$]+\([\w$.]+,\(e,\{{get:t\}}\)=>\{{let\{{resumeState:[\w$]+,collaborationMode:[\w$]+\}}=t\(([\w$]+),e\)', body)
    assert inner, 'collaborationModeState selector'
    sel = inner.group(1)
    assert re.search(rf'(?<![\w$]){sel}=[\w$]+\.[\w$]+\([\w$.]+,\(e,\{{get:t\}}\)=>null==e\?null:t\([\w$]+,\{{hostId:', body), 'selector body'
    at = body.index('n.d(t,{')
    assert not re.search(r'(?<![\w$])os:\(\)=>', body[at:body.index('})', at)]), 'os export already used'
    return replace(body, z.group(0), f'{z.group(0)}os:()=>{sel},')


def patch_renderer(source):
    source = stored_meta(source)
    source = patch_manager(source)
    source = edit_last_user_turn(source)
    source = in_module(source, 'qFGj', export_os)
    # visible turns are not loaded item by item when their details are deferred
    source = sub_once(source, r'return null==([\w$]+)\|\|\1\.hasLoadedOldest\|\|\1\.isLoadingOlder\?null:\{beforeItemId:',
                      lambda m: f'return null=={m.group(1)}||{m.group(1)}.hasLoadedOldest||{m.group(1)}.deferredLocalDetails||{m.group(1)}.isLoadingOlder?null:{{beforeItemId:')
    return source


def patch_host(source):
    source = stored_meta(source)
    source = patch_manager(source, ensure_first_page=False)
    return edit_last_user_turn(source)


FACADE_ANCHOR = re.compile(r'([\w$]+)=([\w$]+)\.getConversation\(e\)\),null!=\1&&\((?="resumed"===\1\.resumeState)')


def patch_facade(source):
    """app-server-host.js: the conversation facade (renderer calls arrive here over RPC). Its
    ensureConversationFirstPage resumes with source "view" before anything opens the chat, so the stored
    first page has to be taken here. The helper is self contained: manager methods only."""
    start = HELPERS.index('async function ensureStoredLocalChatFirstPage(')
    end = HELPERS.index('async function readStoredLocalTurnSummaries(')
    helper = HELPERS[start:end].replace('ensureStoredLocalChatFirstPage', 'ensureStoredLocalChatFirstPageFacade')
    assert 'ensureStoredLocalChatFirstPageFacade' not in source
    source = sub_once(source, FACADE_ANCHOR.pattern,
                      lambda m: m.group() + f'await ensureStoredLocalChatFirstPageFacade({m.group(2)},e,{m.group(1)})||')
    # function declaration at the end of the file: hoisted in the script scope, which encloses the facade class
    return source + '\n;' + helper


def discover_facade(stream, base, entries):
    found = []
    for path, entry in entries:
        if re.fullmatch(r'\.vite/build/[\w.-]+\.js', path):
            text = read_text(stream, base, entry)
            if 'ensureConversationFirstPage(e,t,r,n){' in text and FACADE_ANCHOR.search(text):
                found.append(path)
    return found


# ---------------------------------------------------------------- patch 2: UI readers
def patch_thread_ui(source):
    key = module_of(source, r'LocalConversationPane:\(\)=>')

    def edit(body):
        sel = re.findall(r'(?<![\w$])([\w$]+)=n\("qFGj"\)', body)
        assert len(sel) == 1, sel
        sel = sel[0]
        # component: read the flag next to the history hook, with the accessors the component already uses
        call = re.search(r'\{lazyViewport:[\w$]+,historyDataSource:[\w$]+,historyBoundaryCoordinator:[\w$]+\}=function\(e\)\{', body)
        assert call, 'history hook call'
        cid = re.search(rf'(?<![\w$])([\w$]+)\.L\(([\w$]+)\.W\({sel}\.Ou,([\w$]+)\)\)', body)
        assert cid, 'conversation id'
        hook, fam, conv = cid.groups()
        body = replace(body, call.group(),
                       f'requireStoredHistoryScroll={hook}.L({fam}.W({sel}.os,{conv}))?.storedHistoryReady===!0,' + call.group())
        arg = re.search(r'\}\(\{scope:[\w$]+,carbonPreview:[\w$]+,conversationId:' + conv + r',isBackgroundSubagentsEnabled:', body)
        assert arg, 'hook call args'
        body = replace(body, arg.group(), arg.group().replace('}({scope:', '}({requireStoredHistoryScroll:requireStoredHistoryScroll,scope:'))
        # hook: take the flag, keep it in one more memo slot, hand it to the coordinator
        cache = re.search(r'function\(e\)\{let t,n,r,l,a,i,o=\(0,[\w$]+\.c\)\(21\),\{scope:', body)
        assert cache, 'hook memo cache'
        body = replace(body, cache.group(), cache.group().replace('.c)(21),{scope:', '.c)(22),{requireStoredHistoryScroll:storedScroll,scope:'))
        dep = re.search(r'\|\|o\[12\]!==([\w$]+)\)\{let e=', body)
        assert dep, 'hook memo condition'
        body = replace(body, dep.group(), f'||o[12]!=={dep.group(1)}||o[21]!==storedScroll){{let e=')
        store = re.search(r'o\[12\]=([\w$]+),o\[13\]=r,o\[14\]=l\}else', body)
        assert store, 'hook memo store'
        body = replace(body, store.group(), f'o[12]={store.group(1)},o[13]=r,o[14]=l,o[21]=storedScroll}}else')
        inst = re.search(r'onPageApplied:[\w$]+,proximityThresholdPx:([\w$]+)\?\.proximityThresholdPx\}\)', body)
        assert inst, 'coordinator construction'
        body = replace(body, inst.group(), inst.group()[:-2] + ',requireStoredHistoryScroll:storedScroll})')
        sig = re.search(r'getVirtualizedTurnListApi:[\w$]+,onPageApplied:[\w$]+,proximityThresholdPx:[\w$]+\}\)\{let ', body)
        assert sig, 'coordinator signature'
        body = replace(body, sig.group(), sig.group().replace('}){let ', ',requireStoredHistoryScroll:storedHistoryScroll}){let '))
        return replace(body, 'requireUserScroll:!1,fetchBoundary:', 'requireUserScroll:storedHistoryScroll===!0,fetchBoundary:')

    return in_module(source, key, edit)


def patch_model_ui(source):
    # the derived thread-state module reads resumeState from Klvb, which has no storedHistoryReady: import qFGj too
    pat = r'resumeState:([\w$]+)\(([\w$]+)\.n,([\w$]+)\)\?\?void 0,turnCount:\1\(\2\.V,\3\)'
    key = module_of(source, pat)

    def edit(body):
        var = re.search(pat, body).group(2)
        body = sub_once(body, rf'(?<=[\s,;(]){re.escape(var)}=n\("Klvb"\)', lambda mm: mm.group() + ',SHSelM=n("qFGj")')
        return sub_once(body, pat,
                        lambda m: f'resumeState:{m.group(1)}(SHSelM.os,{m.group(3)})?.storedHistoryReady?"resumed":'
                                  f'{m.group(1)}({m.group(2)}.n,{m.group(3)})??void 0,turnCount:{m.group(1)}({m.group(2)}.V,{m.group(3)})')

    return in_module(source, key, edit)


# 26.1218: `th=o.L(i.W(h.A,eO)),tf=o.L(i.W(h.z,eO)),tm=th&&"resumed"===tf.resumeState`
MODEL_SETTINGS = re.compile(
    r'(?<![\w$])([\w$]+)=([\w$]+)\.L\(([\w$]+)\.W\(([\w$]+)\.z,([\w$]+)\)\),([\w$]+)=([\w$]+)&&"resumed"===\1\.resumeState')


def patch_model_settings(source):
    def repl(m):
        v, hk, fam, mod, tid, flag, base = m.groups()
        return (f'{v}={hk}.L({fam}.W({mod}.z,{tid})),'
                f'storedHistoryReadyFlag={hk}.L({fam}.W({mod}.os,{tid}))?.storedHistoryReady===!0,'
                f'{flag}={base}&&("resumed"==={v}.resumeState||storedHistoryReadyFlag)')
    key = module_of(source, MODEL_SETTINGS.pattern)

    def edit(body):
        m = MODEL_SETTINGS.search(body)
        assert re.search(rf'(?<![\w$]){m.group(4)}=n\("qFGj"\)', body), 'selector module import'
        new, count = MODEL_SETTINGS.subn(repl, body)
        assert count == 1
        return new

    return in_module(source, key, edit)


# ---------------------------------------------------------------- patch 3: the details button
DETAIL_BUTTON = '''function StoredTurnDetailsButton({hostId, threadId, turnId, expand}) {
  const scope = (0,SDS.g)(SDT.G);
  const [status, setStatus] = (0,SDR.useState)("idle");
  const korean = (document.documentElement.lang || navigator.language).toLowerCase().startsWith("ko");
  const labels = korean
    ? {idle: "작업 기록 보기", loading: "작업 기록 불러오는 중…", error: "작업 기록 다시 불러오기"}
    : {idle: "Show work details", loading: "Loading work details…", error: "Retry loading work details"};
  async function load() {
    setStatus("loading");
    try {
      await (0,SDM.V)(scope, hostId).loadOlderConversationTurnsPage(
        threadId, {turnId, loadStoredDetails: true},
      );
      expand?.(false);
      setStatus("idle");
    } catch (error) {
      console.warn("Failed to load stored turn details", error);
      setStatus("error");
    }
  }
  return (0,SDJ.jsx)("button", {
    type: "button",
    className: "text-secondary hover:text-primary px-1 py-1 text-sm text-left disabled:opacity-60",
    "data-testid": "stored-turn-work-details",
    "aria-busy": status === "loading",
    disabled: status === "loading",
    onClick: load,
    children: labels[status],
  });
}
'''

# module ids of the modules the button needs (jsx runtime, scope hooks, route scope atom, conversation manager, react);
# the same ids the turn view module of 26.1209 already imports for these purposes
BUTTON_MODULES = {'SDJ': 'Kkz8', 'SDS': 'fsOb', 'SDT': 'HDKH', 'SDM': 'tR6j', 'SDR': 'PsLZ'}


def change_turn_view(source):
    key = module_of(source, r'\.c\)\(\d+\),\{continuationHistory:[\w$]+,hasMcpAppSessionResults:')

    def edit(body):
        hdr = re.search(r'n\.d\(t,\{K:\(\)=>([\w$]+)\}\);', body)
        assert hdr and body.count('n.d(t,{K:()=>') == 1, 'turn view export header'
        # every module the button imports is one the chunk already imports
        for name in BUTTON_MODULES.values():
            assert f'n("{name}")' in source, name
        imports = 'var ' + ','.join(f'{k}=n("{v}")' for k, v in BUTTON_MODULES.items()) + ';\n'
        body = body[:hdr.end()] + imports + DETAIL_BUTTON + body[hdr.end():]

        props = re.search(r'\{continuationHistory:[\w$]+,hasMcpAppSessionResults:[^}]*?conversationId:([\w$]+),hostId:([\w$]+),'
                          r'[^}]*?turnId:([\w$]+),clientUserMessageId:[^,]+,mcpTurn:([\w$]+),turn:[\w$]+,'
                          r'[^}]*?onSetCollapsed:([\w$]+),[^}]*\}=e,', body)
        assert props and body.count(props.group()) == 1, 'turn component props'
        conv, host, turn_id, mcp_turn, set_collapsed = props.groups()

        # the single summary row: `if(<cond>||push("agent-activity-summary",..),..)`
        stmt = re.search(r'(?<=\})if\((?=null==[\w$]+\|\|"terminal"!==[\w$]+&&\(null==[\w$]+\|\|null!=[\w$]+\)&&\([\w$]+\|\|null==[\w$]+\|\|"worked"===[\w$]+\.status\)\|\|([\w$]+)\("agent-activity-summary",)', body)
        assert stmt and body.count('"agent-activity-summary"') == 1, 'summary statement'
        push = stmt.group(1)
        assert re.search(rf'(?<![\w$]){re.escape(push)}=\(e,t,n\)=>\{{let\{{source:', body), 'push helper'
        assert props.start() < stmt.start(), 'order'
        new = (f'const hasDeferredWork = null != {turn_id} &&\n'
               f'  {mcp_turn}?.itemsPagination?.deferredLocalDetails === true &&\n'
               f'  {mcp_turn}.itemsPagination.hasLoadedOldest === false;\n'
               f'if (hasDeferredWork) {push}("stored-turn-work-details", (0,SDJ.jsx)(StoredTurnDetailsButton, {{\n'
               f'  hostId: {host}, threadId: {conv}, turnId: {turn_id}, expand: {set_collapsed},\n'
               f'}}), {{canFollow: false}});\n'
               'if(hasDeferredWork||')
        return body[:stmt.start()] + new + body[stmt.end():]

    return in_module(source, key, edit)


# ---------------------------------------------------------------- app.asar side: owl code cache
def drop_cache_entries(names):
    def edit(source):
        cache = json.loads(source)
        for name in names:
            if name not in cache:
                raise ValueError(f'no cache entry for {name}')
            del cache[name]
            del cache['oneByteSourceHashes'][name]
        return json.dumps(cache, ensure_ascii=False, separators=(',', ':'))
    return edit


# ---------------------------------------------------------------- assembly
def read_text(stream, base, entry):
    stream.seek(base + int(entry['offset']))
    return stream.read(entry['size']).decode('utf-8')


def discover_web(stream, base, entries):
    """Content scans: webview.asar members for each patch (all must be found exactly once, except float copies)."""
    found = {'float': [], 'settings': [], 'renderer': [], 'thread_ui': [], 'model_ui': [], 'turn_view': []}
    for path, entry in entries:
        if 'unpacked' in entry or not re.fullmatch(r'webview/assets/(async/)?[\w.-]+\.js', path):
            continue
        text = read_text(stream, base, entry)
        if 'name:"chatgpt.quick-chat"' in text and 'surfaceOwner' in text:
            if any(len(FLOAT_OLD.findall(g)) == 1 and g.count('name:"chatgpt.quick-chat"') == 2
                   for g in (m.group() for m in FLOAT_WRAPPER.finditer(text))):
                found['float'].append(path)
        if '"resumed"===' in text and MODEL_SETTINGS.search(text):
            found['settings'].append(path)
        if COMPOSER_OLD in text and 'async loadTurnItemsInner(' in text and 'hasLocalHistorySubscription' in text:
            found['renderer'].append(path)
        if 'historyBoundaryCoordinator' in text and 'requireUserScroll:!1,fetchBoundary:' in text:
            found['thread_ui'].append(path)
        if re.search(r'resumeState:[\w$]+\([\w$]+\.n,[\w$]+\)\?\?void 0,turnCount:', text):
            found['model_ui'].append(path)
        if 'activitySummaryWithoutAssistant' in text and '"agent-activity-summary"' in text and 'continuationHistory:' in text:
            found['turn_view'].append(path)
    return found


def discover_app(stream, base, entries):
    hosts = []
    for path, entry in entries:
        if not re.fullmatch(r'\.vite/build/app-server-host[\w.-]*\.js', path):
            continue
        text = read_text(stream, base, entry)
        if COMPOSER_OLD in text and 'needsMcpRegistrationResume(' in text and 'async loadTurnItemsInner(' in text:
            hosts.append(path)
    return hosts


def build_asar(source_path, output, changes, identity=False):
    """Layout preserving rewrite: the original data region is copied verbatim (the archive shares one blob between
    identical files), changed members are appended at the end and only their header entries are edited."""
    patched = {}
    with source_path.open('rb') as original:
        base, index = read_index(original)
        entries = sorted(members(index), key=lambda member: int(member[1]['offset']))
        if identity:
            changes = {}
        data_size = source_path.stat().st_size - base
        append_at = data_size
        for path, entry in entries:
            if path not in changes:
                continue
            original.seek(base + int(entry['offset']))
            data = original.read(entry['size'])
            integrity = entry['integrity']
            assert hashlib.sha256(data).hexdigest() == integrity['hash'], path
            data = changes[path](data.decode('utf-8')).encode('utf-8')
            block = integrity['blockSize']
            integrity['hash'] = hashlib.sha256(data).hexdigest()
            integrity['blocks'] = [hashlib.sha256(data[i:i + block]).hexdigest()
                                   for i in range(0, len(data), block)]
            entry['size'] = len(data)
            entry['offset'] = str(append_at)
            append_at += len(data)
            if path.endswith('.js'):
                check = WORK / (Path(path).name + '.mjs')
                check.write_bytes(data)
                subprocess.run([NODE, '--check', str(check)], check=True)
            patched[path] = data
        assert set(patched) == set(changes)
        header = json.dumps(index, ensure_ascii=False, separators=(',', ':')).encode()
        inner = struct.pack('<I', len(header)) + header
        inner += bytes(-len(inner) % 4)
        with output.open('xb') as target:
            target.write(struct.pack('<III', 4, len(inner) + 4, len(inner)))
            target.write(inner)
            original.seek(base)
            shutil.copyfileobj(original, target, length=8 * 1024 * 1024)
            for path in sorted(patched, key=lambda p: int(next(e for q, e in entries if q == p)['offset'])):
                target.write(patched[path])
        shutil.copymode(source_path, output)
    print(f'Built {output} ({len(patched)} changed files)')
    for path in sorted(patched):
        print('  changed', path)


def build(out_app, out_web, identity=False):
    WORK.mkdir(exist_ok=True)
    app_changes, web_changes = {}, {}
    if not identity:
        with SOURCE_WEB.open('rb') as f:
            base, index = read_index(f)
            entries = sorted(members(index), key=lambda member: int(member[1]['offset']))
            found = discover_web(f, base, entries)
        for key in ('renderer', 'thread_ui', 'model_ui', 'turn_view'):
            assert len(found[key]) == 1, (key, found[key])
        assert len(found['float']) == FLOAT_COPIES, found['float']
        assert len(found['settings']) == MODEL_SETTINGS_COUNT, found['settings']
        plan = {}
        for key, fn in (('renderer', patch_renderer), ('thread_ui', patch_thread_ui), ('model_ui', patch_model_ui),
                        ('turn_view', change_turn_view), ('settings', patch_model_settings), ('float', patch_float)):
            for path in found[key]:
                plan.setdefault(path, []).append(fn)
        for path, fns in plan.items():
            def composed(source, fns=fns):
                for fn in fns:
                    source = fn(source)
                return source
            web_changes[path] = composed
        print('composed:', {p: [f.__name__ for f in fns] for p, fns in plan.items()})
        with SOURCE_APP.open('rb') as f:
            base, index = read_index(f)
            entries = sorted(members(index), key=lambda member: int(member[1]['offset']))
            hosts = discover_app(f, base, entries)
            facades = discover_facade(f, base, entries)
        assert len(hosts) == 1, hosts
        assert len(facades) == 1 and facades != hosts, facades
        app_changes[facades[0]] = patch_facade
        app_changes[hosts[0]] = patch_host
        app_changes['.owl-cjs-cache.json'] = drop_cache_entries(hosts + facades)
        print('web members:', {k: v for k, v in found.items()})
        print('app members:', hosts, facades)
    build_asar(SOURCE_APP, out_app, app_changes, identity)
    build_asar(SOURCE_WEB, out_web, web_changes, identity)


if __name__ == '__main__':
    build(Path(sys.argv[2]), Path(sys.argv[3]), identity='--identity' in sys.argv)
