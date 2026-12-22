@Retention("SOURCE")
@interface Mark { value: string = "ok" }

@Mark("ok")
class C {}
