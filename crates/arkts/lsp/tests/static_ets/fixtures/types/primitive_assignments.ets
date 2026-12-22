// Primitive and literal assignments for static ETS. Positive lines are
// accepted; negative lines publish 2318 at the value expression.
let count: int = 1;
let whole: int = 1.0;
let narrowed: int = 1.5;
let byteValue: byte = 128;
let shortValue: short = 42;
let ratio: double = 1;
let flag: boolean = 1;
let text: string = 1;
let literal: "on" = "off";
let goodLiteral: "on" = "on";
let goodBoolean: boolean = true;
let badBoolean: int = true;
let charValue: char = c'a';
let charFromInt: char = 65;
let notString: string = c'a';
let badFloat: float = 1e300;
let goodFloat: float = 1.25;
let goodFloatLiteral: float = 1.25f;

function main(): void {
  count = "one";
  count = 2;
  text = 2;
}
