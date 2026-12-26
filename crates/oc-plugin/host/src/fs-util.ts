// What upstream's GUI file reader takes from `@opencode/util/fs-util` (packages/core/src/plugin/gui.ts, 2.6.7).
//
// `gui.ts` uses `FSUtil.contains` alone. The real module also brings in `mime-types`, globbing and the Effect file
// system nodes, none of which the helper runs, so build.ts resolves gui.ts's import here instead. The function is
// upstream's (packages/util/src/fs-util.ts), unchanged.

import path, { type PlatformPath } from "node:path"

export namespace FSUtil {
  export function contains(parent: string, child: string, platform: PlatformPath = path) {
    const result = platform.relative(parent, child)
    return result === "" || (!platform.isAbsolute(result) && result !== ".." && !result.startsWith(`..${platform.sep}`))
  }
}
