/**
 * VoiceHub：遥控器直传会话的行为测试。
 *
 * 编排器和 RemoteTransport 都用真的，只把宿主的三个 IPC（poll / ack / reject）、provider、
 * 麦克风换成可控的假实现。断言的是用户能感知的结果：录音用哪个音源开的、结束后键盘能不能
 * 马上接着录、宿主那边的会话有没有被释放、悬浮窗上出现了什么。
 *
 * 这里钉住的都是真实出过的问题：启动中途被停止后打开了本机麦克风、录音取消后键盘 PTT
 * 一直被挡、忙碌时拒绝遥控请求却把正在进行的录音的悬浮窗改掉。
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
    probe: {
      editable: true, hwnd: '100', focusHwnd: '101', process: 'notepad.exe',
      probeId: 1, verdict: 'editable', detail: 'test',
    } as Record<string, unknown>,
    /** 宿主 remote_voice_poll 依次返回的包；空了就是「没有会话」。 */
    packets: [] as Array<Record<string, unknown>>,
    acked: [] as number[],
    rejected: [] as number[],
    /** 放在 remote_voice_ack 上的一次性闸门：不空时 ACK 挂起，直到测试放行。 */
    ackGate: null as null | (() => Promise<void>),
  }
})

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
    // 宿主的语音错误事件是编排器自己 listen 的，记下来才能在测试里发。
    listen: vi.fn((name: string, cb: Handler) => {
      if (name === 'voicehub-voice-error') h.on(name)(cb)
      return Promise.resolve(() => {})
    }),
    muteSystemOutput: fn(),
    restoreSystemOutput: fn(),
    deleteAudioFile: fn(),
    getClientRuntimeInfo: vi.fn(() => Promise.resolve({ deviceId: 'test' })),
    getRecordingContext: vi.fn(() => Promise.resolve({
      appContext: { processName: 'notepad.exe', windowTitle: 'Untitled', reason: 'test' },
      probe: h.probe,
    })),
    getProbeResult: vi.fn(() => Promise.resolve(h.probe)),
    pasteText: vi.fn(() => Promise.resolve({ ok: true, strategy: 'clipboard' })),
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
  // 假采集记下「用哪个设备开的」：遥控器会话必须是 REMOTE_MIC_ID，键盘录音必须是真实设备。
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

vi.mock('../../remoteCapture', () => ({
  REMOTE_MIC_ID: '__remote-mic__',
  feedRemoteCapture: vi.fn(),
  openRemoteCapture: vi.fn(async () => ({ label: 'Remote', deviceId: '__remote-mic__', groupId: 'remote', devices: [] })),
  closeRemoteCapture: vi.fn(),
}))

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(async (cmd: string, args: { id?: number }) => {
    if (cmd === 'remote_voice_poll') return h.packets.shift() ?? null
    if (cmd === 'remote_voice_ack') {
      h.acked.push(args.id as number)
      // 闸门挂起时 ACK 停在半途，测试用它构造「ACK 在途」的交错。
      if (h.ackGate) await h.ackGate()
      return true
    }
    if (cmd === 'remote_voice_reject') { h.rejected.push(args.id as number); return undefined }
    return undefined
  }),
}))

const provider = vi.hoisted(() => ({
  mode: 'server',
  callbacks: null as null | Record<string, (...args: unknown[]) => void>,
  calls: [] as string[],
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
vi.mock('../../store', async (importOriginal) => ({
  ...(await importOriginal<Record<string, unknown>>()),
  getSetting: vi.fn(async (_key: string, fallback: unknown) => fallback),
  addHistory: vi.fn(async () => {}),
  updateHistoryRecord: vi.fn(async () => {}),
  deleteHistory: vi.fn(async () => {}),
  getPromptPresets: vi.fn(async () => []),
  getActivePresetId: vi.fn(async () => 'intent'),
  setActivePresetId: vi.fn(async () => {}),
}))
vi.mock('../../debugLog', () => ({ addRuntimeEvent: vi.fn() }))
vi.mock('../../audioFileService', () => ({
  saveRecordingAudio: vi.fn(async (id: string) => `C:/audio/${id}.wav`),
}))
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

import * as bridge from '../../bridge'
import { startCapture } from '../../audio'
import { resolveMicPlan } from '../../micRouting'
import { addHistory } from '../../store'
import { REMOTE_MIC_ID, feedRemoteCapture } from '../../remoteCapture'
import { RemoteTransport } from '../RemoteTransport'
import { RecorderOrchestrator } from '../RecorderOrchestrator'

// ── 驱动工具 ──

function emit(name: string, payload?: unknown) {
  for (const cb of h.handlers[name] ?? []) cb(payload)
}

async function flush(times = 20) {
  for (let i = 0; i < times; i++) await Promise.resolve()
  await new Promise((resolve) => setTimeout(resolve, 0))
  for (let i = 0; i < times; i++) await Promise.resolve()
}

/** 轮询到条件成立；传输层每 25ms 轮询一次宿主，用真实定时器等它。 */
async function waitFor(cond: () => boolean, what: string, timeoutMs = 3000) {
  const until = Date.now() + timeoutMs
  while (!cond()) {
    if (Date.now() > until) throw new Error(`timed out waiting for: ${what}`)
    await new Promise((resolve) => setTimeout(resolve, 5))
  }
  await flush()
}

/** 宿主发出「遥控器语音键按下」；等编排器进入录音。 */
async function beginRemoteSession(id = 1) {
  h.packets.push({ type: 'start', id })
  await waitFor(() => orch.getState() === 'recording', 'remote recording to start')
}

/** 让「取上下文」这一步停住，直到测试放行。 */
function holdContext() {
  let release!: () => void
  vi.mocked(bridge.getRecordingContext).mockImplementationOnce(() => new Promise((resolve) => {
    release = () => resolve({
      appContext: { processName: 'notepad.exe', windowTitle: 'Untitled', reason: 'test' },
      probe: h.probe,
    })
  }) as ReturnType<typeof bridge.getRecordingContext>)
  return () => release()
}

/** 喂 n 秒 16 kHz 的音频帧（每帧 128 采样，与 AudioWorklet 一致）。 */
function feedAudio(seconds: number) {
  const frames = Math.round((seconds * 16000) / 128)
  for (let i = 0; i < frames; i++) {
    const frame = new Int16Array(128)
    for (let s = 0; s < frame.length; s++) frame[s] = s % 2 === 0 ? 3000 : -3000
    h.data?.(frame.buffer.slice(0))
    h.pcm?.(frame)
  }
}

/** 每次开采集用的设备 id，按调用顺序。 */
const captureDevices = () => vi.mocked(startCapture).mock.calls.map((call) => call[0])

/** 悬浮窗上出现过的全部载荷（present 与 update 都算）。 */
function overlayPayloads(): Array<Record<string, unknown>> {
  return [
    ...vi.mocked(bridge.presentOverlay).mock.calls,
    ...vi.mocked(bridge.updateOverlay).mock.calls,
  ].map((call) => (call[0] ?? {}) as Record<string, unknown>)
}

let orch: RecorderOrchestrator

async function startedOrchestrator() {
  orch = new RecorderOrchestrator()
  await orch.init()
  await flush()
  return orch
}

/** 键盘按住说话：等编排器用本机麦克风进入录音。 */
async function beginKeyboardRecording() {
  emit('ptt-down')
  await waitFor(() => orch.getState() === 'recording', 'keyboard recording to start')
}

beforeEach(() => {
  for (const key of Object.keys(h.handlers)) delete h.handlers[key]
  h.packets = []
  h.acked = []
  h.rejected = []
  h.ackGate = null
  h.data = null
  h.pcm = null
  // 清掉 bridge 上所有假实现的调用记录（不清实现本身），上一个用例的调用不能漏进这一个。
  for (const value of Object.values(bridge) as unknown as Array<{ mockClear?: () => void }>) value.mockClear?.()
  vi.mocked(startCapture).mockClear()
  vi.mocked(resolveMicPlan).mockClear()
  provider.connect.mockReset().mockImplementation(async (cbs: Record<string, (...args: unknown[]) => void>) => { provider.callbacks = cbs })
  provider.start.mockReset().mockImplementation(() => true)
  provider.stop.mockReset().mockImplementation(() => true)
  provider.cancel.mockReset()
  provider.sendAudio.mockReset()
  provider.disconnect.mockReset()
  provider.isReady.mockReset().mockImplementation(() => true)
})

afterEach(() => {
  orch?.cleanup()
})

describe('遥控器会话的音源', () => {
  it('遥控器录音用远程音源开采集，不查麦克风、不做虚拟声卡规避', async () => {
    await startedOrchestrator()
    await beginRemoteSession()

    expect(captureDevices()).toEqual([REMOTE_MIC_ID])
    expect(resolveMicPlan).not.toHaveBeenCalled()
    expect(h.acked).toEqual([1])
  })

  it('遥控器录音期间，键盘的按下与松开都不会打断它', async () => {
    await startedOrchestrator()
    await beginRemoteSession()

    // 键盘 PTT 的「松开」在 upstream 里会停止当前录音；不按音源隔离的话，
    // 遥控器录音录到一半按一下键盘 PTT，就把遥控器这段停掉了。
    emit('ptt-down')
    emit('ptt-up')
    emit('hands-free', {})
    await flush()

    expect(orch.getState()).toBe('recording')
    expect(captureDevices()).toEqual([REMOTE_MIC_ID])
    expect(provider.start).toHaveBeenCalledTimes(1)
    expect(provider.stop).not.toHaveBeenCalled()
  })

  it('遥控器录音期间不显示键盘录音的长按时限提示；键盘录音时照常显示', async () => {
    await startedOrchestrator()
    await beginRemoteSession()
    vi.mocked(bridge.updateOverlay).mockClear()
    emit('timeout-warning')
    await flush()
    expect(overlayPayloads().some((payload) => payload.warning)).toBe(false)

    emit('escape', { mode: 'cancel_recording', token: 1 })
    await waitFor(() => orch.getState() === 'idle', 'cancel to finish')

    await beginKeyboardRecording()
    vi.mocked(bridge.updateOverlay).mockClear()
    emit('timeout-warning')
    await flush()
    expect(overlayPayloads().some((payload) => payload.warning)).toBe(true)
  })
})

describe('遥控器会话的结束', () => {
  it('遥控器松开：录音进入识别并正常完成，宿主会话被释放，之后键盘能接着录', async () => {
    await startedOrchestrator()
    await beginRemoteSession()
    feedAudio(2)

    h.packets.push({ type: 'audio', id: 1, samples: [], ended: true })
    await waitFor(() => orch.getState() === 'processing', 'remote recording to stop')
    expect(h.rejected).toContain(1)

    provider.callbacks!.onFinal({ asrText: '你好', llmText: '你好', text: '你好', asrMs: 120, llmMs: 0, durationSec: 2 })
    await flush(60)
    provider.callbacks!.onDone()
    await waitFor(() => orch.getState() === 'idle', 'run to finish')

    await beginKeyboardRecording()
    expect(captureDevices()[captureDevices().length - 1]).not.toBe(REMOTE_MIC_ID)
  })

  it('遥控器录音被 Esc 取消：键盘 PTT 立刻可用，宿主会话被释放', async () => {
    await startedOrchestrator()
    await beginRemoteSession()
    feedAudio(1)

    emit('escape', { mode: 'cancel_recording', token: 1 })
    await waitFor(() => orch.getState() === 'idle' && h.rejected.includes(1), 'cancel to finish and release the host session')

    // 宿主那边的按键还没松：会话已被主动释放，键盘录音不能再被挡着。
    await beginKeyboardRecording()
    expect(captureDevices()[captureDevices().length - 1]).not.toBe(REMOTE_MIC_ID)
  })

  it('识别阶段报错：远程会话同样结束，键盘 PTT 恢复可用', async () => {
    await startedOrchestrator()
    await beginRemoteSession()
    feedAudio(2)

    h.packets.push({ type: 'audio', id: 1, samples: [], ended: true })
    await waitFor(() => orch.getState() === 'processing', 'remote recording to stop')
    provider.callbacks!.onError('quota exceeded')
    await waitFor(() => orch.getState() === 'idle', 'failure to finish')

    await beginKeyboardRecording()
    expect(captureDevices()[captureDevices().length - 1]).not.toBe(REMOTE_MIC_ID)
  })
})

describe('启动还没走完时就结束了', () => {
  it('正常松开：启动走完后立即收尾，全程没有打开过本机麦克风', async () => {
    await startedOrchestrator()
    const release = holdContext()
    h.packets.push({ type: 'start', id: 1 })
    await waitFor(() => orch.getState() !== 'idle' || vi.mocked(bridge.getRecordingContext).mock.calls.length > 0, 'start to reach the context step')

    await orch.stopRemoteRecording()
    release()
    await waitFor(() => orch.getState() === 'idle' && h.rejected.includes(1), 'deferred stop to finish')

    expect(captureDevices()).toEqual([REMOTE_MIC_ID])
    expect(resolveMicPlan).not.toHaveBeenCalled()
  })

  it('出错停止：这一代被取消并提示原因，不送去识别', async () => {
    await startedOrchestrator()
    const release = holdContext()
    h.packets.push({ type: 'start', id: 1 })
    await waitFor(() => vi.mocked(bridge.getRecordingContext).mock.calls.length > 0, 'start to reach the context step')

    await orch.stopRemoteRecording('Remote capture stopped')
    release()
    await waitFor(() => orch.getState() === 'idle', 'deferred cancel to finish')

    expect(overlayPayloads().some((payload) => payload.errorMessage === 'Remote capture stopped')).toBe(true)
    expect(provider.start).toHaveBeenCalledTimes(1)
    expect(provider.cancel).toHaveBeenCalled()
    expect(captureDevices()).toEqual([REMOTE_MIC_ID])
  })
})

describe('忙碌时的遥控请求', () => {
  it('键盘录音进行中按下遥控器：拒绝，且不动当前录音的悬浮窗，Esc 仍然可以取消它', async () => {
    await startedOrchestrator()
    await beginKeyboardRecording()
    feedAudio(1)
    vi.mocked(bridge.presentOverlay).mockClear()
    vi.mocked(bridge.updateOverlay).mockClear()

    expect(await orch.startRemoteRecording()).toBe(false)
    await flush()

    expect(orch.getState()).toBe('recording')
    expect(overlayPayloads().map((payload) => payload.state).filter(Boolean)).not.toContain('error')
    expect(captureDevices()).toHaveLength(1)

    emit('escape', { mode: 'cancel_recording', token: 1 })
    await waitFor(() => orch.getState() === 'idle', 'cancel to finish')
  })

  it('录音进行中收到宿主的语音错误：只记日志，不改当前录音的悬浮窗', async () => {
    await startedOrchestrator()
    await beginKeyboardRecording()
    vi.mocked(bridge.presentOverlay).mockClear()
    vi.mocked(bridge.updateOverlay).mockClear()

    // Tauri 的 listen 回调收到的是 { payload } 信封，宿主 emit 的是字符串。
    emit('voicehub-voice-error', { payload: '上一段录音正在处理，请稍后重试' })
    await flush()

    expect(orch.getState()).toBe('recording')
    expect(overlayPayloads().some((payload) => payload.state === 'error')).toBe(false)
  })

  it('空闲时收到宿主的语音错误：照常显示，错误正文随 { payload } 信封到达', async () => {
    await startedOrchestrator()
    emit('voicehub-voice-error', { payload: '上一段录音正在处理，请稍后重试' })
    await flush()

    expect(overlayPayloads().some((payload) => payload.state === 'error' && payload.errorMessage === '上一段录音正在处理，请稍后重试')).toBe(true)
    await waitFor(() => orch.getState() === 'idle', 'error toast to settle')
  })
})
describe('启动期间的两次停止', () => {
  /** 把「开始启动并停在取上下文」包成一个步骤，返回放行函数。 */
  async function startWhileHeld(): Promise<() => void> {
    await startedOrchestrator()
    const release = holdContext()
    h.packets.push({ type: 'start', id: 1 })
    await waitFor(() => vi.mocked(bridge.getRecordingContext).mock.calls.length > 0, 'start to reach the context step')
    return release
  }

  it('先报错再普通松开：错误不被抹掉，仍按失败取消', async () => {
    const release = await startWhileHeld()
    await orch.stopRemoteRecording('quota exceeded')
    await orch.stopRemoteRecording()
    release()
    await waitFor(() => orch.getState() === 'idle', 'deferred cancel to finish')

    expect(overlayPayloads().some((payload) => payload.errorMessage === 'quota exceeded')).toBe(true)
    expect(overlayPayloads().some((payload) => payload.state === 'result')).toBe(false)
    expect(captureDevices()).toEqual([REMOTE_MIC_ID])
    expect(provider.cancel).toHaveBeenCalled()
  })

  it('先普通松开再报错：升级为失败取消，同样不送去识别', async () => {
    const release = await startWhileHeld()
    await orch.stopRemoteRecording()
    await orch.stopRemoteRecording('quota exceeded')
    release()
    await waitFor(() => orch.getState() === 'idle', 'deferred cancel to finish')

    expect(overlayPayloads().some((payload) => payload.errorMessage === 'quota exceeded')).toBe(true)
    expect(overlayPayloads().some((payload) => payload.state === 'result')).toBe(false)
    expect(captureDevices()).toEqual([REMOTE_MIC_ID])
    expect(provider.cancel).toHaveBeenCalled()
  })

  it('有挂起停止时启动自身失败：按启动失败收尾，挂起的错误不再单独提示', async () => {
    await startedOrchestrator()
    const release = holdContext()
    h.packets.push({ type: 'start', id: 1 })
    await waitFor(() => vi.mocked(bridge.getRecordingContext).mock.calls.length > 0, 'start to reach the context step')
    await orch.stopRemoteRecording('quota exceeded')
    provider.connect.mockRejectedValueOnce(new Error('boom'))
    release()
    await waitFor(() => orch.getState() === 'idle', 'the failed start to settle')

    expect(overlayPayloads().some((payload) => payload.errorMessage === 'recorder.startFailed')).toBe(true)
    expect(overlayPayloads().some((payload) => payload.errorMessage === 'quota exceeded')).toBe(false)
    expect(captureDevices()).toEqual([REMOTE_MIC_ID])
  })
})

describe('错误包不顶掉失败卡', () => {
  it('Provider 已显示失败卡时收到远程错误包：失败卡保留，不被 showError 接管', async () => {
    await startedOrchestrator()
    await beginRemoteSession()
    feedAudio(2)

    // 不发正常结束包：让传输层保持对会话的认领（active 仍是本 id），错误包才能真的
    // 走进 stopRemoteRecording(error) 的取消分支。录音中直接报 Provider 错误。
    // 挂住历史保存，把「失败卡在屏上、run 还没收尾」的窗口拉宽到测试能精确投放错误包；
    // 不挂的话 resetToIdle 可能在错误包被轮询前就跑完，守卫根本没机会执行。
    let releaseHistory!: () => void
    vi.mocked(addHistory).mockImplementationOnce(() => new Promise<void>((resolve) => { releaseHistory = () => resolve() }))
    provider.callbacks!.onError('quota exceeded')
    await waitFor(() => overlayPayloads().some((payload) => payload.state === 'failure'), 'the failure card')

    h.packets.push({ type: 'audio', id: 1, samples: [], ended: true, error: 'remote session dropped' })
    await waitFor(() => h.packets.length === 0, 'the error packet to be drained')
    await flush()

    // 核心断言：showError 没有接管（没有 error 载荷）。
    expect(overlayPayloads().some((payload) => payload.state === 'error')).toBe(false)
    releaseHistory()
    await waitFor(() => orch.getState() === 'idle', 'the run to settle')

    const failureCards = overlayPayloads().filter((payload) => payload.state === 'failure')
    expect(failureCards.length).toBeGreaterThan(0)
    expect(JSON.stringify(failureCards)).not.toContain('remote session dropped')
  })
})

describe('传输层的会话认领', () => {
  /** 独立构造传输层：recorder 全部可控，ACK 挂在 h.ackGate 闸门上。 */
  it('ACK 在途时放弃会话：迟到的成功 ACK 不把旧 id 重新认领回来', async () => {
    // feedRemoteCapture 的 spy 是模块级的、跨用例累积（正常结束的用例会喂空样本包），
    // 本用例只关心自己这段时间的调用。
    vi.mocked(feedRemoteCapture).mockClear()
    const recorder = {
      startRemoteRecording: vi.fn(async () => true),
      stopRemoteRecording: vi.fn(async () => {}),
    }
    let releaseAck!: () => void
    h.ackGate = () => new Promise<void>((resolve) => { releaseAck = resolve })
    const transport = new RemoteTransport(recorder)
    transport.start()
    // poll → start 包 → active=1 → 启动 → ACK 挂在闸门上。
    h.packets.push({ type: 'start', id: 1 })
    await waitFor(() => h.acked.length > 0, 'the ack to be in flight')

    // 启动期间会话被放弃（Esc 的 resetToIdle 路径）：active 清空、宿主会话释放。
    transport.releaseSession()
    releaseAck()
    await flush()

    // 迟到的音频包：会话已被放弃，不得再喂进采集。
    h.packets.push({ type: 'audio', id: 1, samples: [1, 2], ended: false })
    await waitFor(() => h.packets.length === 0, 'the stale packet to be polled')
    await flush()

    expect(vi.mocked(feedRemoteCapture)).not.toHaveBeenCalled()
    expect(recorder.stopRemoteRecording).not.toHaveBeenCalled()
  })
})
