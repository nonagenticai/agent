@proof @console
Feature: The case verdicts table stacks on a phone

  @verify=AC-1
  Scenario: The case verdicts table stacks at phone width
    Given I am signed in to the console as the tenant admin
    And I open a case with gate verdicts
    When I set the viewport to 390 by 844
    Then the verdicts table does not scroll sideways
    And each verdict cell shows its label
