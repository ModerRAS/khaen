/**
 * Pinia 容器：把现有模块级 store 包一层 defineStore（不改内部逻辑，状态仍是同一批 ref）。
 * 目的：统一容器 + devtools 可观测；页面继续按原方式导入模块函数/状态，行为不变。
 */
import { defineStore } from 'pinia'
import * as audioProfile from './audioProfile'
import * as calibration from './calibration'
import * as channels from './channels'
import * as control from './control'
import * as limits from './limits'
import * as live from './live'
import * as meta from './meta'
import * as mic from './mic'
import * as motu from './motu'
import * as pending from './pending'
import * as routing from './routing'
import * as session from './session'
import * as status from './status'
import * as system from './system'
import * as version from './version'
import * as drafts from './drafts'

export const useAudioProfileStore = defineStore('audioProfile', () => ({ ...audioProfile }))
export const useCalibrationStore = defineStore('calibration', () => ({ ...calibration }))
export const useChannelsStore = defineStore('channels', () => ({ ...channels }))
export const useControlStore = defineStore('control', () => ({ ...control }))
export const useLimitsStore = defineStore('limits', () => ({ ...limits }))
export const useLiveStore = defineStore('live', () => ({ ...live }))
export const useMetaStore = defineStore('meta', () => ({ ...meta }))
export const useMicStore = defineStore('mic', () => ({ ...mic }))
export const useMotuStore = defineStore('motu', () => ({ ...motu }))
export const usePendingStore = defineStore('pending', () => ({ ...pending }))
export const useRoutingStore = defineStore('routing', () => ({ ...routing }))
export const useSessionStore = defineStore('session', () => ({ ...session }))
export const useStatusStore = defineStore('status', () => ({ ...status }))
export const useSystemStore = defineStore('system', () => ({ ...system }))
export const useVersionStore = defineStore('version', () => ({ ...version }))

/** 启动时实例化全部 store（devtools 里能直接看到 15 个容器；不改变任何模块行为）。 */
export function installStoreRegistry(): void {
  useAudioProfileStore()
  useCalibrationStore()
  useChannelsStore()
  useControlStore()
  useLimitsStore()
  useLiveStore()
  useMetaStore()
  useMicStore()
  useMotuStore()
  usePendingStore()
  useRoutingStore()
  useSessionStore()
  useStatusStore()
  useSystemStore()
  useVersionStore()
  drafts.useDraftInspectorStore()
}
