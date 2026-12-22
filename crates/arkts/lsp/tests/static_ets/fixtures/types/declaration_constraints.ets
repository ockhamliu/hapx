final class Base {}
class Derived extends Base {}
final class Unrelated {}
class Separate extends Unrelated {}

class Early extends Later {}
final class Later {}

native function implemented(value: int): int {
    return value;
}

native function declared(value: int): int;

class Holder {
    native constructor();
    native constructor(value: int) {
    }
    native method(value: int): int {
        return value;
    }
}
