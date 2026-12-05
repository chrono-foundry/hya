/** Debounced recursive file watching for the dev tools. */
import { watch, type FSWatcher } from "node:fs"

/**
 * Call `onChange` once `debounceMs` after the last change under any of
 * `dirs`, with the changed paths. An editor's save (write, rename, chmod)
 * becomes one call.
 */
export function watchTrees(dirs: string[], onChange: (paths: string[]) => void, debounceMs = 100): () => void {
  const changed = new Set<string>()
  let timer: ReturnType<typeof setTimeout> | undefined
  const watchers: FSWatcher[] = dirs.map((dir) => watch(dir, { recursive: true }, (_event, file) => {
    if (file) changed.add(`${dir}/${file}`)
    clearTimeout(timer)
    timer = setTimeout(() => {
      const paths = [...changed]
      changed.clear()
      onChange(paths)
    }, debounceMs)
  }))
  return () => {
    clearTimeout(timer)
    for (const watcher of watchers) watcher.close()
  }
}
