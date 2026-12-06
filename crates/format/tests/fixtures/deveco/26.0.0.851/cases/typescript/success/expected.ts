export interface User {
  id: number;
  name: string
}

export const user: User = { id: 1, name: 'Ada' }

export function greet(u: User): string {
  return `Hello ${u.name}`
}
