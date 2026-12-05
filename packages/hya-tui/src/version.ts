import { frontendVersion, isBackendVersionSupported, minimumBackendVersion } from "../frontend-version"

export const tuiVersion: string = frontendVersion
export const backendVersionError = (v: string) => isBackendVersionSupported(v) ? undefined : `backend ${v || "unknown"} is incompatible with frontend ${tuiVersion}; requires backend >= ${minimumBackendVersion}`
