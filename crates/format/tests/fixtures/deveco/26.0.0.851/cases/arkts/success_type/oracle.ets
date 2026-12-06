type Id = string | number
type Pair<T, U> = { first: T; second: U }

interface Container<T> {
  value: T;

  map<U>(f: (value: T) => U): Container<U>
}

function identity<T>(value: T): T {
  return value
}
