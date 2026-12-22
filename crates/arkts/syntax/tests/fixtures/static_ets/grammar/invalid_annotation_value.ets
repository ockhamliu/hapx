class Value {}

@interface Mark { value: string }

@Mark({ value: new Value() })
class Decorated {}
