export interface Box<T> {
  value: T;
  label: string;
  tag?: string;
}

export interface Page<T> {
  title: string;
  item: T;
}

export declare function box<T>(value: T): Box<T>;

export declare function page<T>(title: string, item: T): Page<T>;

export type Maybe<T> = T | undefined;
