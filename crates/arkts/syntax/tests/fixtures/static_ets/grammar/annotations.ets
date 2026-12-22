@interface Mark {
  value: string = "ok"
  count: number = 1
}

enum Color { Red, Green }

@Mark("ok")
class Decorated {}

@Mark({ value: "ok", count: 1 })
class Named {}

@Mark({ value: Color.Red })
class Colored {}

@Mark("field")
class Holder {
  @Mark("member")
  value: string = "ok"

  @Mark("method")
  method(@Mark("parameter") input: string) {}
}
