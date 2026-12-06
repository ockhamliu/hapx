const answer: number = 42
let name = 'hapx'

function add(a: number, b: number): number {
  return a + b
}

class Greeter {
  private greeting: string = 'hi';

  greet(name: string): string {
    return this.greeting + ', ' + name
  }
}

interface Point {
  x: number;
  y: number
}
