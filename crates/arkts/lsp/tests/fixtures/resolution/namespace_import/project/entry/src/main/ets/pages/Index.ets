import * as ns from './mod';

@Entry
@Component
struct Index {
  build() {
    Column() {
      Text(ns.first())
    }
  }
}
