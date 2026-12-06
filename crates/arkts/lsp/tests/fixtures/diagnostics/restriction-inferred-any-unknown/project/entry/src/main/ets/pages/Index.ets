function anyValue(): any {
  return 1;
}

function unknownValue(): unknown {
  return 1;
}

function concreteValue(): number {
  return 1;
}

const inferredAny = anyValue();
const inferredUnknown = unknownValue();
const inferredConcrete = concreteValue();
