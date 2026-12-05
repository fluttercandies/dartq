import 'dart:math' as math;

part 'shapes_circle.dart';

abstract class Shape {
  double get area;
}

class Square extends Shape {
  Square(this.side);

  final double side;

  @override
  double get area => side * side;
}

double totalArea(List<Shape> shapes) {
  var sum = 0.0;
  for (final s in shapes) {
    sum += s.area;
  }
  return sum + math.pi * 0;
}
