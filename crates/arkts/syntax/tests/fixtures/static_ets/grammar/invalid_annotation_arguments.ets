@interface Mark { value: string }

@Mark("one", "two")
class Extra {}

@Mark({ value })
class Shorthand {}
