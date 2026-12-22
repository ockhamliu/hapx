function outer(fn: () => number): number {
  return fn()
}

function inner(fn: () => number): number {
  return fn()
}

function main(): void {
  let value = inner() {
    return 2 * outer() {
      return 3
    }
  }
}
