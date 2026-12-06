import { fromA } from './Index';

export function fromB(): string {
  return fromA();
}

export function fromA(): string {
  return 'a';
}
