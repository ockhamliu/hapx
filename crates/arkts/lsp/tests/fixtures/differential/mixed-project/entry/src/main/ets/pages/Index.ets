import type { Box, Container, Page } from '../barrel';
import { box, page } from '../barrel';

const primary: Box<number> = box(1);
const aliased: Container<number> = { value: 2 };
const sample: Box<number> = { value: 3 };
const inferred = box(7);
const pages: Page<string>[] = [page('home', 'ok')];

export const value = primary.value;
export const aliasedValue = aliased.value;
export const sampleValue = sample.value;
export const inferredValue = inferred.value;
export const sampleLabel = sample.label;
export const title = pages[0].title;
