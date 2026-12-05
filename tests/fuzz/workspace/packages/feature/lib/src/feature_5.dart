import 'package:core/core.dart';

/// Feature 5, built on [Model5].
class Feature5 {
  Feature5(this.model);

  final Model5 model;

  int run(int input) {
    final base = helper5(model.value, input);
    return base + model.compute(input);
  }

  String label() => describe5(model);
}

Feature5 makeFeature5(int v) => Feature5(Model5(v));

var listedFeature = 2;
