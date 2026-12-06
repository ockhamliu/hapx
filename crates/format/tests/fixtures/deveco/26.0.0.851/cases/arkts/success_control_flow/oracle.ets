function f(x: number): void {
  if (x > 0) {
    console.info('positive')
  } else if (x < 0) {
    console.info('negative')
  } else {
    console.info('zero')
  }
  for (let i = 0; i < 10; i++) {
    console.info(String(i))
  }
  while (x > 0) {
    x--
  }
  switch (x) {
    case 0:
      break;
    default:
      break
  }
}
