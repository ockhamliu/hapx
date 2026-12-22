import type { Box } from '../barrel';
import { box } from '../barrel';

export const mismatch: Box<string> = box(1);
export const primitive: number = 'text';
export const unknown = missingValue;
