/**
 * VoiceHub：划词讲解卡的行为测试。
 *
 * 用真实的编排器和 OverlayService（bridge 换成记录调用的假实现），把讲解卡协议的两端
 * 钉住：卡片显示时代次（cardToken）必须一路传到悬浮窗；用户已经放弃等待的迟到结果
 * 不再弹卡。两者都是真实出过的问题——代次没传过去时，原生接管的 Ctrl+C 既不复制
 * 也不交还给用户原来的程序。
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'

type Handler = (payload?: unknown) => void

const h = vi.hoisted(() => {
  const handlers: Record<string, Handler[]> = {}
  const on = (name: string) => (cb: Handler) => {
    ;(handlers[name] ||= []).push(cb)
    return () => {}
  }
  return {
    handlers,
    on,
    pcm: null as null | ((frame: Int16Array) => void),
    data: null as null | ((buffer: ArrayBuffer) => void),
    settings: {} as Record<string, unknown>,
  }
})

const SELECTED = {
  source: 'selection',
  textBefore: '前文',
  selectedText: '需要解释的一段原文',
  textAfter: '后文',
  selectionTruncated: false,
}
const NOT_EDITABLE = {
  editable: false, hwnd: '200', focusHwnd: '201', process: 'chrome.exe',
  probeId: 2, verdict: 'not_editable', detail: 'test',
}

vi.mock('../../bridge', () => {
  const fn = () => vi.fn(() => Promise.resolve(undefined))
  return {
    presentOverlay: fn(),
    showOverlay: fn(),
    hideOverlay: fn(),
    updateOverlay: fn(),
    setEscapeActionMode: fn(),
    setCardHotkeys: fn(),
    copyText: fn(),
    emit: fn(),
    listen: vi.fn(() => Promise.resolve(() => {})),
    muteSystemOutput: fn(),
    restoreSystemOutput: fn(),
    deleteAudioFile: fn(),
    getClientRuntimeInfo: vi.fn(() => Promise.resolve({ deviceId: 'test' })),
    // 选中了一段文字，焦点在不可编辑的网页上。
    getRecordingContext: vi.fn(() => Promise.resolve({
      appContext: { processName: 'chrome.exe', windowTitle: 'Page', reason: 'test', textContext: SELECTED },
      probe: NOT_EDITABLE,
    })),
    getProbeResult: vi.fn(() => Promise.resolve(NOT_EDITABLE)),
    pasteText: vi.fn(() => Promise.resolve({ ok: false, strategy: 'clipboard' })),
    getOverlayHealth: fn(),
    onPTTDown: h.on('ptt-down'),
    onPTTUp: h.on('ptt-up'),
    onToggleHandsFree: h.on('hands-free'),
    onPTTTimeoutWarning: h.on('timeout-warning'),
    onEscapeAction: h.on('escape'),
    onCardDismissed: h.on('card-dismissed'),
    onCardHotkey: h.on('card-hotkey'),
    notifyCardDismissed: fn(),
  }
})

vi.mock('../../audio', async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  startCapture: vi.fn(async (
    _mic: unknown,
    onData: (buffer: ArrayBuffer) => void,
    _onVolume: unknown,
    onPcm: (frame: Int16Array) => void,
  ) => {
    h.data = onData
    h.pcm = onPcm
    return { label: 'Test Mic', deviceId: 'default', groupId: 'g1', devices: [] }
  }),
  stopCapture: vi.fn(async () => {
    h.data = null
    h.pcm = null
  }),
}))
vi.mock('../../micRouting', async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  resolveMicPlan: vi.fn(async () => ({
    plan: { deviceId: 'default', reason: 'default', avoidedName: '', chosenName: '' },
    endpoints: [],
  })),
}))

const provider = vi.hoisted(() => ({
  mode: 'server',
  callbacks: null as null | Record<string, (...args: unknown[]) => void>,
  connect: vi.fn(),
  start: vi.fn(),
  stop: vi.fn(),
  cancel: vi.fn(),
  sendAudio: vi.fn(),
  disconnect: vi.fn(),
  isReady: vi.fn(),
}))
vi.mock('../../transcription', () => ({
  getProvider: () => provider,
  MID_SESSION_DISCONNECT_ERROR: 'mid_session_disconnect',
}))
vi.mock('../../transcription/serverAiSource', () => ({ getRuntimeServerAiSource: () => 'managed' }))

const store = vi.hoisted(() => ({ history: [] as Array<Record<string, unknown>> }))
vi.mock('../../store', async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  getSetting: vi.fn(async (key: string, fallback: unknown) => (key in h.settings ? h.settings[key] : fallback)),
  addHistory: vi.fn(async (record: Record<string, unknown>) => { store.history.push(record) }),
  updateHistoryRecord: vi.fn(async () => {}),
  deleteHistoryRecord: vi.fn(async () => {}),
  deleteHistory: vi.fn(async () => {}),
  getPromptPresets: vi.fn(async () => []),
  getActivePresetId: vi.fn(async () => 'intent'),
  setActivePresetId: vi.fn(async () => {}),
}))
vi.mock('../../debugLog', () => ({ addRuntimeEvent: vi.fn() }))
vi.mock('../../audioFileService', () => ({
  saveRecordingAudio: vi.fn(async (id: string) => `C:/audio/${id}.wav`),
}))
vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn(async () => undefined) }))
vi.mock('../../textInsertion', () => ({
  captureActiveInsertionTarget: vi.fn(() => 'external'),
  clearCapturedInsertionTarget: vi.fn(),
  startInsertionTargetTracking: vi.fn(),
  stopInsertionTargetTracking: vi.fn(),
  insertTextIntoCapturedOrActiveElement: vi.fn(() => ({ ok: false })),
}))
vi.mock('../../personalization/store', async () => ({
  getAppPromptRules: vi.fn(async () => []),
  getUserStats: vi.fn(async () => (await import('../../personalization/defaults')).createDefaultUserStats()),
  recordSessionStats: vi.fn(async () => (await import('../../personalization/defaults')).createDefaultUserStats()),
}))
vi.mock('../../../stores/activePreset', () => ({ setActivePresetKnown: vi.fn() }))
vi.mock('@/i18n', () => ({ t: (key: string) => key, getLocale: () => 'zh-CN' }))
// 后处理默认透传；放弃相关用例用它构造「替换规则清空了文本 / 抛错」。
vi.mock('../../textPostProcess', async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  applyTextTransforms: vi.fn(),
}))

import * as bridge from '../../bridge'
import { applyTextTransforms } from '../../textPostProcess'
import { RecorderOrchestrator } from '../RecorderOrchestrator'

function emit(name: string, payload?: unknown) {
  for (const cb of h.handlers[name] ?? []) cb(payload)
}

async function flush(times = 20) {
  for (let i = 0; i < times; i++) await Promise.resolve()
  if (!vi.isFakeTimers()) await new Promise((resolve) => setTimeout(resolve, 0))
  for (let i = 0; i < times; i++) await Promise.resolve()
}

function feedAudio(seconds: number) {
  const frames = Math.round((seconds * 16000) / 128)
  for (let i = 0; i < frames; i++) {
    const frame = new Int16Array(128)
    for (let s = 0; s < frame.length; s++) frame[s] = s % 2 === 0 ? 3000 : -3000
    h.data?.(frame.buffer.slice(0))
    h.pcm?.(frame)
  }
}

function overlayPayloads(): Array<Record<string, unknown>> {
  return [
    ...vi.mocked(bridge.presentOverlay).mock.calls,
    ...vi.mocked(bridge.updateOverlay).mock.calls,
  ].map((call) => (call[0] ?? {}) as Record<string, unknown>)
}

/** AI 真的改写了选区：识别到的是口令，整理结果是替换后的原文。 */
const SELECTION_EDIT_RESULT = {
  asrText: '翻译成英文',
  llmText: 'A passage that needs an explanation.',
  asrMs: 120,
  llmMs: 300,
  durationSec: 2,
  contextApplied: true,
}

let orch: RecorderOrchestrator

/** 选中不可编辑网页上的一段文字，按住说完 2 秒，停在 processing。 */
async function recordSelectionCommand() {
  orch = new RecorderOrchestrator()
  await orch.init()
  await flush()
  emit('ptt-down')
  await flush(60)
  if (orch.getState() !== 'recording') throw new Error(`not recording: ${orch.getState()}`)
  feedAudio(2)
  emit('ptt-up')
  await flush(60)
  expect(orch.getState()).toBe('processing')
}

// 只假造定时器和 Date；performance.now 保持真实，录音时长按喂进去的采样数算。
// 超时兜底用的是 window.setTimeout；测试环境里把 window 指向全局对象，假定时器才接得上。
const fakeTimers = () => {
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'setInterval', 'clearInterval', 'Date'] })
  vi.stubGlobal('window', globalThis)
}

beforeEach(() => {
  for (const key of Object.keys(h.handlers)) delete h.handlers[key]
  store.history = []
  h.settings = { aiEnabled: true, contextAwareWritingEnabled: true }
  // 清掉 bridge 上所有假实现的调用记录（不清实现本身），上一个用例的调用不能漏进这一个。
  for (const value of Object.values(bridge) as unknown as Array<{ mockClear?: () => void }>) value.mockClear?.()
  // 某个用例会把目标改成「可编辑」；实现会跨用例残留，所以每个用例都从默认场景重新开始，
  // 否则后面「不可编辑目标」的用例实际上走的是粘贴路径。
  vi.mocked(bridge.getRecordingContext).mockReset().mockImplementation(() => Promise.resolve({
    appContext: { processName: 'chrome.exe', windowTitle: 'Page', reason: 'test', textContext: SELECTED },
    probe: NOT_EDITABLE,
  }))
  vi.mocked(bridge.presentOverlay).mockClear()
  vi.mocked(bridge.updateOverlay).mockClear()
  vi.mocked(bridge.setEscapeActionMode).mockClear()
  vi.mocked(bridge.setCardHotkeys).mockClear()
  provider.connect.mockReset().mockImplementation(async (cbs: Record<string, (...args: unknown[]) => void>) => { provider.callbacks = cbs })
  provider.start.mockReset().mockImplementation(() => true)
  provider.stop.mockReset().mockImplementation(() => true)
  provider.cancel.mockReset()
  provider.sendAudio.mockReset()
  provider.disconnect.mockReset()
  provider.isReady.mockReset().mockImplementation(() => true)
  // 后处理默认透传：现有用例测的是分流，不是文本变换本身。
  vi.mocked(applyTextTransforms).mockReset().mockImplementation(async (text: string) => text)
})

afterEach(() => {
  orch?.cleanup()
  vi.unstubAllGlobals()
  vi.useRealTimers()
})

describe('划词讲解卡', () => {
  it('不可编辑目标上的选区编辑结果走阅读卡：代次随载荷传到悬浮窗，不尝试粘贴', async () => {
    await recordSelectionCommand()

    provider.callbacks!.onFinal(SELECTION_EDIT_RESULT)
    await flush(80)

    const card = overlayPayloads().find((payload) => payload.state === 'result')
    expect(card, 'no result card was presented').toBeTruthy()
    // 第一次录音的代次是 1；原生侧的 Ctrl+C / Esc 接管就是按这个代次注册的。
    expect(card!.cardToken).toBe(1)
    expect(card!.resultMarkdown).toBe(SELECTION_EDIT_RESULT.llmText)
    expect(vi.mocked(bridge.setCardHotkeys).mock.calls.some((call) => call[0].includes('copy') && call[1] === 1)).toBe(true)
    expect(bridge.pasteText).not.toHaveBeenCalled()
    expect(store.history).toHaveLength(1)
    expect(orch.getState()).toBe('idle')
  })

  it('可编辑目标保持粘贴替换，不弹阅读卡', async () => {
    vi.mocked(bridge.getRecordingContext).mockResolvedValue({
      appContext: { processName: 'notepad.exe', windowTitle: 'Untitled', reason: 'test', textContext: SELECTED },
      probe: { ...NOT_EDITABLE, editable: true, verdict: 'editable' },
    } as never)
    await recordSelectionCommand()

    provider.callbacks!.onFinal(SELECTION_EDIT_RESULT)
    await flush(80)

    expect(overlayPayloads().some((payload) => payload.state === 'result')).toBe(false)
    expect(vi.mocked(bridge.pasteText).mock.calls.map((call) => call[0])).toContain(SELECTION_EDIT_RESULT.llmText)
  })

  it('用户在宽限期按 Esc 放弃了迟到结果：结果进历史，但不再弹阅读卡', async () => {
    // 假定时器要在录音开始前装好：处理超时的定时器是在进入 processing 时挂上的，
    // 等那之后再换假定时器，它已经是一个真定时器，推进假时间触发不了。
    fakeTimers()
    await recordSelectionCommand()

    // 2 秒音频的处理超时 = 15s + 1s；之后进入「仍在等结果」的宽限期。
    await vi.advanceTimersByTimeAsync(16_100)
    expect(orch.getState()).toBe('idle')
    emit('escape', { mode: 'abandon_late_result', token: 1 })

    provider.callbacks!.onFinal(SELECTION_EDIT_RESULT)
    await vi.advanceTimersByTimeAsync(200)
    await flush(80)

    // 目标不可编辑，所以这里「没有卡片」只能是因为用户放弃了——对照用例证明同一份结果
    // 没被放弃时是会弹卡的。
    expect(vi.mocked(bridge.pasteText)).not.toHaveBeenCalled()
    expect(overlayPayloads().some((payload) => payload.state === 'result')).toBe(false)
    expect(vi.mocked(bridge.setCardHotkeys).mock.calls.some((call) => call[0].length > 0)).toBe(false)
    expect(store.history).toHaveLength(1)
    expect(store.history[0]).toMatchObject({ llmText: SELECTION_EDIT_RESULT.llmText })
  })

  it('对照：没有放弃时，同一份迟到的结果照常弹阅读卡', async () => {
    fakeTimers()
    await recordSelectionCommand()

    await vi.advanceTimersByTimeAsync(16_100)
    provider.callbacks!.onFinal(SELECTION_EDIT_RESULT)
    await vi.advanceTimersByTimeAsync(200)
    await flush(80)

    const card = overlayPayloads().find((payload) => payload.state === 'result')
    expect(card).toBeTruthy()
    expect(card!.cardToken).toBe(1)
  })

  it('放弃迟到结果后文本被后处理清空：不再弹「后处理清空」失败卡，历史照常保留', async () => {
    fakeTimers()
    await recordSelectionCommand()

    await vi.advanceTimersByTimeAsync(16_100)
    emit('escape', { mode: 'abandon_late_result', token: 1 })
    // 「替换规则把文本清空」：hasText=false 且 asrHadText=true，上游会弹失败卡。
    vi.mocked(applyTextTransforms).mockResolvedValueOnce('')
    provider.callbacks!.onFinal(SELECTION_EDIT_RESULT)
    await vi.advanceTimersByTimeAsync(200)
    await flush(80)

    expect(overlayPayloads().some((payload) => payload.state === 'failure')).toBe(false)
    expect(overlayPayloads().some((payload) => payload.state === 'result')).toBe(false)
    expect(store.history).toHaveLength(1)
  })

  it('放弃迟到结果后后处理抛错：不弹兜底卡，正常终局', async () => {
    fakeTimers()
    await recordSelectionCommand()

    await vi.advanceTimersByTimeAsync(16_100)
    emit('escape', { mode: 'abandon_late_result', token: 1 })
    vi.mocked(applyTextTransforms).mockRejectedValueOnce(new Error('transform blew up'))
    provider.callbacks!.onFinal(SELECTION_EDIT_RESULT)
    await vi.advanceTimersByTimeAsync(200)
    await flush(80)

    expect(overlayPayloads().some((payload) => payload.state === 'failure')).toBe(false)
    expect(overlayPayloads().some((payload) => payload.state === 'result')).toBe(false)
    expect(overlayPayloads().some((payload) => payload.state === 'fallback')).toBe(false)
    expect(orch.getState()).toBe('idle')
    // 转换失败也不丢结果：历史恰有一条，原文可取回。
    expect(store.history).toHaveLength(1)
    expect(store.history[0]).toMatchObject({ llmText: SELECTION_EDIT_RESULT.llmText })
  })
})
