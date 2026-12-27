import os from 'node:os'

/** Cap on Vitest worker processes so parallel desktop runs don't starve the machine. */
export async function workerSlotLimit() {
  const cpus = typeof os.availableParallelism === 'function' ? os.availableParallelism() : os.cpus().length
  const slots = Number(process.env.VITEST_WORKER_SLOTS) || Math.max(1, Math.floor(cpus / 2))

  return Math.max(1, Math.min(cpus, slots))
}
