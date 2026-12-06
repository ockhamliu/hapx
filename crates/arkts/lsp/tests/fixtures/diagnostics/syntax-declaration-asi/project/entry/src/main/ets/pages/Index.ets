// The semicolon-less declaration shapes the checker used to flag on
// `sample-project`: a declarator whose
// initializer is complete at the end of the line must end there, so the call,
// the `return`, the `if` and the `await` that follow each stay their own
// statement. hvigor's CompileArkTS accepts the same shapes for this SDK, and
// the reference parser reports no diagnostics for any of them.
class Info {
  value: number = 0;
}

function next(): number {
  return 1
}

function callAfterDeclaration(): number {
  let info = new Info()
  return next() + info.value
}

function returnAfterDeclaration(): number {
  let value: number = next()
  return value
}

function ifAfterDeclaration(): number {
  let value = next()
  if (value) {
    return value
  }
  return 0
}

async function awaitAfterDeclaration(): Promise<void> {
  let value = next()
  await value
}

// `SamplePage.ets:29-33` on the same sample:
// a typed, semicolon-less declaration, then a `forEach` call whose argument is
// a single-parameter arrow closure over the declared binding, then the `return`
// of that binding. The declaration's initializer is complete at the end of the
// line, so automatic semicolon insertion ends the declarator list there; the
// arrow parameter, the closure body and the `return` are the sibling items
// they are with the semicolon present.
class SampleData {
  name: string = '';
}

class ArrayList {
  add(_value: SampleData): void {
  }
}

class SampleList {
  items: ArrayList = new ArrayList();

  forEach(_callback: (item: SampleData) => void): void {
  }
}

function formatData(data: SampleList): ArrayList {
  let sampleData: ArrayList = new ArrayList()
  data.forEach(item => {
    sampleData.add(item)
  })
  return sampleData
}

// The same shape with the declaration's `;` present: the terminator question
// does not arise, and the call and the `return` keep the same sibling shape.
function formatDataWithSemicolon(data: SampleList): ArrayList {
  let sampleData: ArrayList = new ArrayList();
  data.forEach(item => {
    sampleData.add(item)
  })
  return sampleData
}
