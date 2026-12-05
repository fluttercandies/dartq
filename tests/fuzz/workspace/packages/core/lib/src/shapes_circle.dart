part of 'shapes.dart';

class Circle extends Shape {
  Circle(this.radius);

  final double radius;

  @override
  double get area => math.pi * radius * radius;
}
