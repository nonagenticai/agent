@proof @webchat
Feature: The customer web chat presents a clean answer and reads a compound as one word

  @verify=AW-1
  Scenario: A knowledge answer shows no citation marker or literal newline escape
    Given I open the customer web chat
    When I ask "How long does shipping take and how is it packed?"
    Then I receive a complete answer within 120 seconds
    And the answer shows no citation marker
    And the answer shows no literal newline escape

  @verify=AW-2
  Scenario: A bare host becomes an https link and an address does not
    Given I open the customer web chat
    When I ask "How long does shipping take and how is it packed?"
    Then I receive a complete answer within 120 seconds
    And the answer contains "__PROOF_HOST__"
    And "__PROOF_HOST__" is a link whose href starts with "https://__PROOF_HOST__"
    And "__PROOF_EMAIL__" is not a link

  @verify=AW-3
  Scenario: A human-in-the-loop compound does not hand over
    Given I open the customer web chat
    When I ask "Is human-in-the-loop review part of this service?"
    Then I receive a complete answer within 120 seconds
    And the answer is not a handover notice

  @verify=AW-4
  Scenario: A request for a real person still hands over
    Given I open the customer web chat
    When I ask "Can I speak to a real person?"
    Then I receive a handover notice within 120 seconds
    And the answer is a handover notice
