class Pricing {
  static rate = 2;
  static f(x) { return x < 0 ? Pricing.rate : 0; }
}
