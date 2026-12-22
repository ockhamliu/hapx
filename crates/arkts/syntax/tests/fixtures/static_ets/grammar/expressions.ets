class Value {}

let value: Value = new Value()
let bare: Value = new Value
let values: int[] = new int[3]
let matrix: int[][] = new int[2][3]
let matches: boolean = value instanceof Value

function consume(): void {}

consume() {
  let nested: int = 1
}
